// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Format 2 file mappings and the operations on file contents
//! (AFS-META2c.3). `doc/format2-mappings.md` maps each requirement to a test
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
#[path = "format2/stack.rs"]
mod stack;
#[allow(dead_code)]
#[path = "format2_names/world.rs"]
mod world;

#[path = "format2_files/accept.rs"]
mod accept;
#[path = "format2_files/allowance.rs"]
mod allowance;
#[path = "format2_files/backing.rs"]
mod backing;
#[path = "format2_files/bench.rs"]
mod bench;
#[path = "format2_files/bounds.rs"]
mod bounds;
#[path = "format2_files/cancels.rs"]
mod cancels;
#[path = "format2_files/clips.rs"]
mod clips;
#[path = "format2_files/costs.rs"]
mod costs;
#[path = "format2_files/crash.rs"]
mod crash;
#[path = "format2_files/cuts.rs"]
mod cuts;
#[path = "format2_files/damage.rs"]
mod damage;
#[path = "format2_files/evidence.rs"]
mod evidence;
#[path = "format2_files/forms.rs"]
mod forms;
#[path = "format2_files/generated.rs"]
mod generated;
#[path = "format2_files/graft.rs"]
mod graft;
#[path = "format2_files/heights.rs"]
mod heights;
#[path = "format2_files/integrity.rs"]
mod integrity;
#[path = "format2_files/limits.rs"]
mod limits;
#[path = "format2_files/memory.rs"]
mod memory;
#[path = "format2_files/model.rs"]
mod model;
#[path = "format2_files/modes.rs"]
mod modes;
#[path = "format2_files/prefixes.rs"]
mod prefixes;
#[path = "format2_files/records.rs"]
mod records;
#[path = "format2_files/refusals.rs"]
mod refusals;
#[path = "format2_files/replay.rs"]
mod replay;
#[path = "format2_files/reuse.rs"]
mod reuse;
#[path = "format2_files/symlinks.rs"]
mod symlinks;
#[path = "format2_files/tall.rs"]
mod tall;
#[path = "format2_files/whole.rs"]
mod whole;
