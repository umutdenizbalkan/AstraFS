// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Format 2 tree traversal and group allocation (AFS-META2c.1).
//! `doc/format2-trees.md` maps each requirement to a test here.

#[allow(dead_code)]
#[path = "format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "format2/rig.rs"]
mod rig;

#[path = "format2_trees/allocate.rs"]
mod allocate;
#[path = "format2_trees/claims.rs"]
mod claims;
#[path = "format2_trees/desk.rs"]
mod desk;
#[path = "format2_trees/floor.rs"]
mod floor;
#[path = "format2_trees/grove.rs"]
mod grove;
#[path = "format2_trees/moves.rs"]
mod moves;
#[path = "format2_trees/pins.rs"]
mod pins;
#[path = "format2_trees/random.rs"]
mod random;
#[path = "format2_trees/relocate.rs"]
mod relocate;
#[path = "format2_trees/search.rs"]
mod search;
#[path = "format2_trees/source.rs"]
mod source;
#[path = "format2_trees/walk.rs"]
mod walk;
