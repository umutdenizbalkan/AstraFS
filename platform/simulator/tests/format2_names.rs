// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Format 2 inode and directory trees and the namespace operations on them
//! (AFS-META2c.2). `doc/format2-namespace.md` maps each requirement to a test
//! here.

#[allow(dead_code)]
#[path = "format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "format2/rig.rs"]
mod rig;

#[path = "format2_names/accept.rs"]
mod accept;
#[path = "format2_names/attributes.rs"]
mod attributes;
#[path = "format2_names/before.rs"]
mod before;
#[path = "format2_names/buckets.rs"]
mod buckets;
#[path = "format2_names/costs.rs"]
mod costs;
#[path = "format2_names/counters.rs"]
mod counters;
#[path = "format2_names/crash.rs"]
mod crash;
#[path = "format2_names/deep.rs"]
mod deep;
#[allow(dead_code)]
#[path = "format2_files/graft.rs"]
mod graft;
#[path = "format2_names/memory.rs"]
mod memory;
#[path = "format2_names/model.rs"]
mod model;
#[path = "format2_names/plant.rs"]
mod plant;
#[path = "format2_names/refusals.rs"]
mod refusals;
#[path = "format2_names/review.rs"]
mod review;
#[path = "format2_names/scale.rs"]
mod scale;
#[path = "format2_names/shared.rs"]
mod shared;
#[path = "format2/stack.rs"]
mod stack;
#[path = "format2_names/stacks.rs"]
mod stacks;
#[path = "format2_names/times.rs"]
mod times;
#[path = "format2_names/verdicts.rs"]
mod verdicts;
#[path = "format2_names/volume.rs"]
mod volume;
#[path = "format2_names/world.rs"]
mod world;

/// Seal an inode leaf after a change of the record in `slot`.
fn inode_seal(page: &mut astrafs_core::Block, slot: usize) {
    let at = 64 + 256 * slot;
    let crc = astrafs_core::format2::inode::record_crc(page[at..at + 256].try_into().unwrap());
    page[at + 252..at + 256].copy_from_slice(&crc.to_le_bytes());
    grove::seal(page);
}
