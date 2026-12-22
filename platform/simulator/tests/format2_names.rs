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
#[path = "format2_names/model.rs"]
mod model;
#[path = "format2_names/scale.rs"]
mod scale;
#[path = "format2_names/world.rs"]
mod world;
