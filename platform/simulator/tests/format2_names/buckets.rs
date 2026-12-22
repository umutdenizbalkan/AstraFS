// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Hash buckets with neighbors. The fixture stores foreign names in the
//! bucket of a real name, so the production hash stays in use.

use crate::{
    plant::{Plant, Plot, packed},
    world::{Done, ORDERS, Op, fresh, name, on, recovered, state_of},
};
use astrafs_core::format2::{Context, dir::entry_key, names::NameError};
use astrafs_simulator::Image;

const NAME: &[u8] = b"the name";

/// A directory of one file with a foreign name at each of `taken` in the
/// bucket of [`NAME`], in leaves of `per_leaf` below nodes of `fan`. `extra`
/// is the position of the name itself.
fn planted(taken: &[u8], extra: Option<u8>, per_leaf: usize, fan: usize) -> (Image, Context) {
    let (new, ctx) = fresh(400, ORDERS[0]);
    let mut plant = Plant::new(&ctx, 1);
    let mut lines: Vec<_> = taken
        .iter()
        .map(|c| (plant.key(NAME, *c), 2, 8, name(u64::from(*c), 255)))
        .collect();
    if let Some(c) = extra {
        lines.push((plant.key(NAME, c), 2, 8, NAME.to_vec()));
    }
    // Entries in other buckets. The first one lies at its own key.
    let outside = name(900, 10);
    lines.push((plant.key(&outside, 0), 2, 8, outside));
    lines.push(((1 << 62) - 7, 2, 8, name(901, 10)));
    lines.sort_unstable();
    let plot = match packed(lines.len(), per_leaf) {
        Plot::Node(leaves) if leaves.len() > fan => {
            let mut row = leaves;
            while row.len() > 1 {
                row = row.chunks(fan).map(|c| Plot::Node(c.to_vec())).collect();
            }
            row.remove(0)
        }
        plot => plot,
    };
    plant.dirs.insert(1, (lines, plot));
    plant.count_links();
    let image = plant.image(&new);
    state_of(&image, &ctx);
    (image, ctx)
}

/// Positions with holes: 5, and all of 60 to 64.
fn holes() -> Vec<u8> {
    (0..128)
        .filter(|c| *c != 5 && !(60..65).contains(c))
        .collect()
}

#[test]
fn a_full_bucket_refuses_and_stays_searchable() {
    let all: Vec<u8> = (0..128).collect();
    for (per_leaf, fan) in [(14, 251), (3, 2), (1, 3)] {
        let (image, ctx) = planted(&all, None, per_leaf, fan);
        let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
            let before = w.state();
            let new = |op: Op| (op, NameError::BucketFull);
            for (op, error) in [
                new(Op::Create(1, NAME.to_vec())),
                new(Op::Mkdir(1, NAME.to_vec())),
                new(Op::Link(2, 1, NAME.to_vec())),
                (Op::Unlink(1, NAME.to_vec()), NameError::NotFound),
            ] {
                assert_eq!(w.run(&op), Err(error), "{op:?}");
            }
            assert_eq!(w.state(), before);
            // One entry from outside the bucket has no room either.
            let op = Op::Rename(1, name(900, 10), 1, NAME.to_vec(), true);
            assert_eq!(w.run(&op), Err(NameError::BucketFull));
        });
        recovered(&image, &ctx);
    }
}

#[test]
fn the_lowest_hole_is_taken_and_no_hole_hides_a_name() {
    for (per_leaf, fan) in [(14, 251), (3, 2), (1, 3)] {
        // The name lies behind both holes, in another leaf and other nodes.
        let taken: Vec<_> = holes().into_iter().filter(|c| *c != 120).collect();
        let (image, ctx) = planted(&taken, Some(120), per_leaf, fan);
        let key = |c| entry_key(&ctx.hash_key, NAME, c).unwrap();
        let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
            let before = w.state();
            assert_eq!(before.find(1, NAME).unwrap().0, key(120));
            // A duplicate, although position 5 is free.
            let create = Op::Create(1, NAME.to_vec());
            assert_eq!(w.run(&create), Err(NameError::Exists));
            assert_eq!(w.run(&Op::Unlink(1, NAME.to_vec())), Ok(Done::Changed));
            let new = w.make(create);
            let state = w.state();
            let (at, entry) = state.find(1, NAME).unwrap();
            assert_eq!((at, entry.inode), (key(5), new));
            for (at, entry) in &before.names[&1] {
                if entry.name != NAME {
                    assert_eq!(state.names[&1].get(at), Some(entry), "a key moved");
                }
            }
            // The rename of a name in the bucket keeps its place at 5.
            assert_eq!(
                w.run(&Op::Rename(1, NAME.to_vec(), 1, NAME.to_vec(), true)),
                Ok(Done::Unchanged)
            );
            w.run(&Op::Rename(
                1,
                NAME.to_vec(),
                1,
                b"elsewhere".to_vec(),
                true,
            ))
            .unwrap();
            w.run(&Op::Rename(
                1,
                b"elsewhere".to_vec(),
                1,
                NAME.to_vec(),
                true,
            ))
            .unwrap();
            assert_eq!(w.state().find(1, NAME).unwrap().0, key(5));
        });
        recovered(&image, &ctx);
    }
}

/// A name that leaves a full bucket makes room for its own return.
#[test]
fn a_rename_out_of_a_full_bucket_and_back() {
    let all: Vec<u8> = (0..128).filter(|c| *c != 77).collect();
    let (image, ctx) = planted(&all, Some(77), 14, 251);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        let away = Op::Rename(1, NAME.to_vec(), 1, b"away".to_vec(), true);
        let back = Op::Rename(1, b"away".to_vec(), 1, NAME.to_vec(), true);
        for _ in 0..3 {
            assert_eq!(w.run(&away), Ok(Done::Changed));
            assert_eq!(w.run(&back), Ok(Done::Changed));
            let key = entry_key(&ctx.hash_key, NAME, 77).unwrap();
            assert_eq!(w.state().find(1, NAME).unwrap().0, key);
        }
    });
    recovered(&image, &ctx);
}
