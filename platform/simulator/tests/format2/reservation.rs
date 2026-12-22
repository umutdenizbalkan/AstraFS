// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One reservation for every legal ring: the mixed shape that fills images
//! and damage reports together.
//!
//! The damage here is a resource stress case. It lies far outside the
//! single-fault guarantee.

use crate::{
    fixture::{Op, Txn, Volume},
    resources::{ANY_DAMAGE, ANY_RING, copies, resource},
    rig::{Memory, commit, formatted, peek, poke, selected, session},
};
use astrafs_core::format2::{
    Context,
    journal::{
        storage::Resource,
        writer::{Clean, CommitOrder},
    },
};
use astrafs_simulator::Image;
use std::collections::BTreeSet;

/// Two `DATA_CHECK` transactions with 256 and 254 new data blocks and a
/// metadata-only follower, padded to 250, 250 and 7 images: a full ring.
#[expect(dead_code, reason = "the shared reservation checks the rest")]
pub struct Mixed {
    pub image: Image,
    pub ctx: Context,
    pub volume: Volume,
    pub txns: [Txn; 3],
    /// Every new data block, in replay order.
    pub data: Vec<u64>,
}

pub fn mixed() -> Mixed {
    let (image, ctx, mut volume) = formatted(CommitOrder::DataCheck, 2000);
    let setup = volume.apply(&[Op::Mkdir("d"), Op::Create("a"), Op::Create("b")]);
    let leaf = setup
        .images
        .iter()
        .find(|(_, b)| b.starts_with(b"AFS2DIRT"))
        .expect("the root directory leaf")
        .1
        .clone();
    volume.quarantine.clear();
    let mut txns = [
        volume.apply(&[Op::Write("a", 0, (0..256).collect())]),
        volume.apply(&[Op::Write("b", 0, (300..554).collect())]),
        volume.apply(&[Op::Touch("a")]),
    ];
    // Pad with copies of a leaf in the free space at the end of the group.
    let mut home = ctx.group.end() - 600;
    for (txn, (sequence, count)) in txns.iter_mut().zip([(3, 250), (4, 250), (5, 7)]) {
        let more = count - txn.images.len() as u64;
        txn.images
            .extend(copies(&leaf, home..home + more, sequence));
        home += more;
    }
    assert!(home <= ctx.group.end());
    // The padding overlaps no live tree, no external data and no other image.
    let data: Vec<_> = txns.iter().flat_map(|t| &t.data).map(|d| d.0).collect();
    let padding = ctx.group.end() - 600..home;
    assert!(
        volume
            .homes
            .keys()
            .chain(&data)
            .all(|b| !padding.contains(b))
    );
    let distinct: BTreeSet<_> = data.iter().collect();
    assert_eq!((data.len(), distinct.len()), (510, 510));

    let ((), image) = session(&image, &ctx, |w, sim| {
        commit(w, sim, &setup).unwrap();
        w.checkpoint(sim, Clean::Never).unwrap();
        for t in &txns {
            commit(w, sim, t).unwrap();
        }
        assert_eq!((w.ring_used(), w.usage().images), (510, 507));
    });
    assert_eq!(selected(&image, &ctx).c, 2);
    Mixed {
        image,
        ctx,
        volume,
        txns,
        data,
    }
}

impl Mixed {
    /// Damage the first `n` new data blocks, after all commits are durable.
    pub fn damaged(&self, n: usize) -> Image {
        self.data[..n]
            .iter()
            .fold(self.image.clone(), |image, block| {
                assert!(peek(&image, *block) != [0; 4096]);
                poke(&image, *block, |b| b[5] ^= 1)
            })
    }
}

/// The ring is inside the logical Q8 limit. Neither of the two fixed splits
/// holds it, and a caller cannot know the shape before the scan.
#[test]
fn separate_tables_leave_a_gap() {
    let m = mixed();
    let image = m.damaged(510);
    let logical = 507 * 4112 + 3 * 64 + 510 * 24 + 24_576;
    assert_eq!(logical, 2_121_792);
    let mut memory = Memory::reserved(&m.ctx, ANY_RING).unwrap();
    assert!(logical <= memory.limits.bytes);
    let e = resource(&image, &m.ctx, &mut memory);
    println!("GAP,any ring,{e:?}");
    assert_eq!(
        (e.resource, e.limit, e.needed),
        (Resource::DamageRecords, 93, 94)
    );
    let mut memory = Memory::reserved(&m.ctx, ANY_DAMAGE).unwrap();
    let e = resource(&image, &m.ctx, &mut memory);
    println!("GAP,any damage,{e:?}");
    assert_eq!((e.limit, e.needed), (505, 507));
}
