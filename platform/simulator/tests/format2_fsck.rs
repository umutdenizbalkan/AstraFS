// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The format 2 checker, its summary repair and the golden images (AFS-META2c.5).
//! `doc/format2-fsck.md` maps each rule to a test here.

#[allow(dead_code)]
#[path = "format2_files/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "format2_files/graft.rs"]
mod graft;
#[allow(dead_code)]
#[path = "format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "format2_orphans/lab.rs"]
mod lab;
#[allow(dead_code)]
#[path = "format2_files/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "format2_names/plant.rs"]
mod plant;
#[allow(dead_code)]
#[path = "format2/rig.rs"]
mod rig;
#[path = "format2/stack.rs"]
mod stack;
#[path = "format2_names/volume.rs"]
mod volume;
#[allow(dead_code)]
#[path = "format2_names/world.rs"]
mod world;

#[path = "format2_fsck/bounds.rs"]
mod bounds;
#[allow(dead_code)]
#[path = "format2_fsck/cases.rs"]
mod cases;
#[path = "format2_fsck/damage.rs"]
mod damage;
#[path = "format2_fsck/events.rs"]
mod events;
#[path = "format2_fsck/gallery.rs"]
mod gallery;
#[path = "format2_fsck/golden.rs"]
mod golden;
#[path = "format2_fsck/hostile.rs"]
mod hostile;
#[path = "format2_fsck/pack.rs"]
mod pack;
#[path = "format2_fsck/scrub.rs"]
mod scrub;
#[path = "format2_fsck/summaries.rs"]
mod summaries;
