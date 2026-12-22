// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Provisional format 2 on a disposable image file: the same bytes as on the
//! simulator, a first writable open, and no reaction from the legacy tools.

use super::*;
use astrafs_core::format2::{
    Context,
    journal::{
        recover::recover,
        storage::{
            Buffers, Damage as DamageRecord, ImageRecord, Limits, Storage, TransactionRecord,
        },
    },
    mkfs::{self, Integrity, MkfsConfig, MkfsError},
};

fn config(blocks: u64) -> MkfsConfig {
    MkfsConfig {
        blocks,
        groups: 1,
        journal: 512,
        volume_id: VOLUME,
        hash_key: [0x24; 16],
        label: [0; 64],
        integrity: Integrity::default(),
        time: Default::default(),
    }
}

#[test]
fn format_and_first_open_on_a_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("format2");
    let blocks = 600;
    let mut image = Image::create(&path, blocks).unwrap();
    mkfs::format(&mut image, &config(blocks)).unwrap();
    assert!(matches!(
        mkfs::format(&mut image, &config(blocks)),
        Err(MkfsError::NotFresh)
    ));
    drop(image);

    let mut sim = Simulator::new(blocks).unwrap();
    mkfs::format(&mut sim, &config(blocks)).unwrap();
    let same = |sim: Simulator| {
        let bytes = fs::read(&path).unwrap();
        let image = sim.into_durable();
        for (n, block) in bytes.as_chunks::<B>().0.iter().enumerate() {
            assert_eq!(*block, image.block(n as u64).unwrap(), "block {n}");
        }
        Simulator::reopen(image)
    };
    let mut sim = same(sim);

    // The first open and a second one, each on a newly opened file.
    for k in [2, 3] {
        let mut image = Image::open(&path).unwrap();
        let choice = mkfs::open_writable(&mut image).unwrap();
        let context = Context::new(choice.decoded(), 1).unwrap();
        let mut pages = [[0; B]; 1];
        let mut storage = Storage {
            pages: &mut pages[..],
            images: &mut [ImageRecord::default(); 1],
            transactions: &mut [TransactionRecord::default(); 1],
            damage: &mut [DamageRecord::default(); 1],
            buffers: &mut Buffers::default(),
            limits: Limits::for_group(&context),
        };
        let r = recover(&mut image, &context, &mut storage).unwrap();
        assert_eq!((r.admission.tail().k, r.traffic.flushes), (k, 2));
        recover(&mut sim, &context, &mut storage).unwrap();
        drop(image);
        sim = same(sim);
    }

    // The existing tools and paths do not know the format.
    let before = fs::read(&path).unwrap();
    assert!(inspect(&path).is_err());
    let output = Command::new(BIN)
        .arg("inspect")
        .arg(&path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(fs::read(&path).unwrap(), before);
}
