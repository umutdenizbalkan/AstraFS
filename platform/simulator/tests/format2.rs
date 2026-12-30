// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Format 2 `mkfs` and journal 5 on the simulated device (AFS-META2b).
//! `doc/format2-journal.md` maps each requirement to a test here.

#[path = "format2/fixture.rs"]
mod fixture;
#[path = "format2/rig.rs"]
mod rig;

#[path = "format2/archive.rs"]
mod archive;
#[path = "format2/crash.rs"]
mod crash;
#[path = "format2/decision.rs"]
mod decision;
#[path = "format2/faults.rs"]
mod faults;
#[path = "format2/history.rs"]
mod history;
#[path = "format2/limits.rs"]
mod limits;
#[path = "format2/mkfs.rs"]
mod mkfs;
#[path = "format2/observer.rs"]
mod observer;
#[path = "format2/other_versions.rs"]
mod other_versions;
#[path = "format2/overlap.rs"]
mod overlap;
#[path = "format2/preflight.rs"]
mod preflight;
#[path = "format2/replay.rs"]
mod replay;
#[path = "format2/reservation.rs"]
mod reservation;
#[path = "format2/resources.rs"]
mod resources;
#[path = "format2/restart.rs"]
mod restart;
#[path = "format2/summaries.rs"]
mod summaries;
#[path = "format2/versions.rs"]
mod versions;
#[path = "format2/writer.rs"]
mod writer;
