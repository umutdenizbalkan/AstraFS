// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Orphans, truncates of more than one transaction and reclamation
//! (AFS-META2c.4). `doc/format2-orphans.md` maps each requirement to a test here.

#[allow(dead_code)]
#[path = "format2_files/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "format2/fixture.rs"]
mod fixture;
#[allow(dead_code, unused_imports)]
#[path = "format2_files/generated.rs"]
mod generated;
#[allow(dead_code)]
#[path = "format2_files/graft.rs"]
mod graft;
#[allow(dead_code)]
#[path = "format2_trees/grove.rs"]
mod grove;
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
#[path = "format2_names/verdicts.rs"]
mod verdicts;
#[path = "format2_names/volume.rs"]
mod volume;
#[allow(dead_code)]
#[path = "format2_names/world.rs"]
mod world;

#[path = "format2_orphans/accept.rs"]
mod accept;
#[path = "format2_orphans/attributes.rs"]
mod attributes;
#[path = "format2_orphans/costs.rs"]
mod costs;
#[path = "format2_orphans/counts.rs"]
mod counts;
#[path = "format2_orphans/crash.rs"]
mod crash;
#[path = "format2_orphans/damage.rs"]
mod damage;
#[path = "format2_orphans/firsts.rs"]
mod firsts;
#[path = "format2_orphans/full.rs"]
mod full;
#[path = "format2_orphans/homes.rs"]
mod homes;
#[path = "format2_orphans/huge.rs"]
mod huge;
#[path = "format2_orphans/lab.rs"]
mod lab;
#[path = "format2_orphans/life.rs"]
mod life;
#[path = "format2_orphans/limits.rs"]
mod limits;
#[path = "format2_orphans/random.rs"]
mod random;
#[path = "format2_orphans/records.rs"]
mod records;
#[path = "format2_orphans/shorter.rs"]
mod shorter;
#[path = "format2_orphans/space.rs"]
mod space;
#[path = "format2_orphans/stopped.rs"]
mod stopped;
#[path = "format2_orphans/tokens.rs"]
mod tokens;
#[path = "format2_orphans/tree.rs"]
mod tree;
#[path = "format2_orphans/turns.rs"]
mod turns;
