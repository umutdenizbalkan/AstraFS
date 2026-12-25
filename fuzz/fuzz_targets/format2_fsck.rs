// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The checker on golden images with up to four resealed edits and one raw block.
//!
//! Every check ends within its reads and its memory. If it finds nothing wrong, the
//! independent raw-block reader accepts the recovered volume. If only summaries are
//! wrong, their repair changes nothing else. With less memory the result is never
//! better than with enough.

#![no_main]
#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_fsck/cases.rs"]
mod cases;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_fsck/hostile.rs"]
mod hostile;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_fsck/pack.rs"]
mod pack;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_names/world.rs"]
mod world;

use astrafs_core::format2::{
    fsck::{self, Options, Status},
    mkfs,
};
use astrafs_properties::format2::Fields;
use astrafs_simulator::Image;
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;
use world::check::{Desk, Findings, still};

/// The golden images with the places of their metadata.
fn seeds() -> &'static [(Image, Vec<u64>)] {
    macro_rules! golden {
        ($($name:literal)*) => {
            [$(&include_bytes!(concat!(
                "../../platform/simulator/tests/golden/", $name, ".gold"
            ))[..]),*]
        };
    }
    static SEEDS: OnceLock<Vec<(Image, Vec<u64>)>> = OnceLock::new();
    SEEDS.get_or_init(|| {
        let all = golden!["fresh" "filled-plain" "filled-digests" "pending-plain"
            "pending-data-check" "orphans" "groups" "sparse-trees"];
        all.iter()
            .map(|packed| {
                let image = cases::image_of(&pack::unpack(packed));
                let blocks = hostile::metadata(&image);
                (image, blocks)
            })
            .collect()
    })
}

fuzz_target!(|data: &[u8]| {
    let mut fields = Fields::new(data);
    let (image, blocks) = &seeds()[usize::from(fields.u8()) % seeds().len()];
    let mut image = image.clone();
    for _ in 0..fields.u8() % 5 {
        image = hostile::edit(&image, blocks, &mut || fields.u64());
    }
    if fields.u8().is_multiple_of(4) {
        // A block from the input, sealed or not.
        let at = blocks[usize::from(fields.u16()) % blocks.len()];
        let sealed = fields.u8().is_multiple_of(2);
        image = rig::poke(&image, at, |b| {
            let body = fields.bytes::<2048>();
            b[64..64 + body.len()].copy_from_slice(&body);
            if sealed {
                grove::seal(b);
            }
        });
    }
    let status = hostile::judge(&image);

    // The same image with less memory.
    let mut device = still(&image);
    let Ok(choice) = mkfs::open(&mut device) else {
        return;
    };
    let mut desk = Desk::new(&choice);
    desk.inodes.cap = usize::from(fields.u8()) % 40;
    desk.owned.cap -= usize::from(fields.u8()) % 2;
    desk.heap.cap = Some(usize::from(fields.u8()) % 16);
    let options = Options {
        data: true,
        ..Options::default()
    };
    let mut found = Findings::default();
    let memory = &mut desk.memory();
    let report = fsck::check(&mut device, &choice, memory, options, &mut found).unwrap();
    if report.status() != Status::ResourceLimit && Some(report.status()) != status {
        // A shortage left out what the full check found, but something is wrong.
        assert!(matches!(
            report.status(),
            Status::Corrupt | Status::Unsupported
        ));
    }
});
