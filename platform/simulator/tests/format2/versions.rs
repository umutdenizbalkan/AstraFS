// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Images of the retired versions and pairs of two versions. Opening one reads the
//! capacity and both header blocks, and nothing else happens to the device. Check,
//! repair, recovery and mount all need what an open returns.

use crate::{
    fixture::Op,
    rig::{MIN_GROUP, commit, config, formatted, poke, reseal, session, store},
};
use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice,
    format2::{
        Field,
        fsck::{Status, header_status},
        header::{CopiesError, Damage, HeaderChoice, feature},
        journal::writer::CommitOrder,
        mkfs::{Integrity, OpenError, format, open, open_writable},
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

const LOOK: [Operation; 3] = [Operation::Capacity, Operation::Read(0), Operation::Read(1)];

/// Name and blocks of each image in `other_versions.txt`.
fn retired() -> Vec<(&'static str, Vec<Block>)> {
    let mut images = Vec::new();
    for line in include_str!("other_versions.txt").lines() {
        let words: Vec<_> = line.split(' ').collect();
        match words[..] {
            ["#", ..] => {}
            ["image", name, blocks] => {
                images.push((name, vec![[0; BLOCK_SIZE]; blocks.parse().unwrap()]));
            }
            [at, bytes] => {
                let at = usize::from_str_radix(at, 16).unwrap();
                let bytes = u128::from_str_radix(bytes, 16).unwrap().to_be_bytes();
                let block = &mut images.last_mut().unwrap().1[at / BLOCK_SIZE];
                block[at % BLOCK_SIZE..][..16].copy_from_slice(&bytes);
            }
            _ => panic!("{line}"),
        }
    }
    images
}

fn image_of(blocks: &[Block]) -> Image {
    let mut sim = Simulator::new(blocks.len() as u64).unwrap();
    for (at, block) in (0..).zip(blocks) {
        sim.write(at, block).unwrap();
    }
    sim.flush().unwrap();
    sim.into_durable()
}

/// Both opens refuse `image` for the same reason and do nothing to it.
fn refusal(image: &Image) -> CopiesError {
    let errors = [open::<Simulator>, open_writable].map(|open| {
        let mut sim = Simulator::reopen(image.clone());
        let error = open(&mut sim).unwrap_err();
        assert_eq!(sim.trace(), LOOK);
        assert_eq!(sim.pending().count(), 0);
        assert!(sim.into_durable() == *image);
        let OpenError::Header(error) = error else {
            panic!("{error:?}")
        };
        error
    });
    assert_eq!(errors[0], errors[1]);
    errors[0]
}

#[test]
fn images_of_retired_versions_are_only_looked_at() {
    let images = retired();
    let names: Vec<_> = images.iter().map(|i| i.0).collect();
    let all = [
        "compact",
        "paged",
        "incremental",
        "grouped",
        "pending_1",
        "pending_3",
    ];
    assert_eq!(names, all);
    for (name, blocks) in &images {
        let found = u32::from(*name == "grouped");
        // The journal of each says which layout it is: these are what the names say.
        let journal = match *name {
            "compact" | "pending_1" => 1,
            "paged" => 2,
            "incremental" | "pending_3" => 3,
            _ => 4,
        };
        assert_eq!(blocks[2][..8], *b"ZAFSJRNL", "{name}");
        assert_eq!(blocks[2][8], journal, "{name}");
        let image = image_of(blocks);
        let error = refusal(&image);
        assert_eq!(error, CopiesError::OtherVersion { found }, "{name}");
        assert_eq!(header_status(&error), Status::Unsupported);
        // One copy is enough to know it.
        for lost in 0..2 {
            for damage in [|b: &mut Block| b.fill(0), |b: &mut Block| b[99] ^= 1] {
                let one = poke(&image, lost, damage);
                assert_eq!(refusal(&one), error, "{name}");
            }
        }
        // A failed read is no verdict about the version.
        for at in [1, 2] {
            let mut sim = Simulator::reopen(image.clone());
            sim.inject_at(at, Fault::Io(Edge::Before)).unwrap();
            assert_eq!(
                open(&mut sim),
                Err(OpenError::Device(SimError::InjectedIo)),
                "{name}"
            );
        }
    }
}

/// A volume with work in its journal, and one copy of its header from another version.
#[test]
fn a_mixed_pair_is_refused_before_any_recovery() {
    let (empty, ctx, mut volume) = formatted(CommitOrder::TwoFlush, 64);
    let txn = volume.apply(&[Op::Create("a")]);
    let ((), live) = session(&empty, &ctx, |w, sim| {
        commit(w, sim, &txn).unwrap();
    });
    assert!(open_writable(&mut Simulator::reopen(live.clone())).is_ok());
    for (name, blocks) in retired() {
        for copy in 0..2 {
            let mixed = store(&live, &[(copy, blocks[copy as usize])]);
            let error = refusal(&mixed);
            let CopiesError::Invalid(e) = error else {
                panic!("{name}: {error:?}")
            };
            assert_eq!((e.address, e.field), (Some(copy), Field::Version));
        }
    }
    // Without the foreign copy the volume is usable, whichever copy is left.
    for copy in 0..2 {
        for (damage, other) in [
            (store(&live, &[(copy, [0; BLOCK_SIZE])]), Damage::Blank),
            (poke(&live, copy, |b| b[99] ^= 1), Damage::BadChecksum),
        ] {
            let choice = open_writable(&mut Simulator::reopen(damage)).unwrap();
            assert!(matches!(
                choice,
                HeaderChoice::Degraded { copy: used, other: o, .. } if (used, o) == (1 - copy, other)
            ));
        }
    }
}

#[test]
fn blank_devices_and_unknown_features_are_told_apart() {
    let blank = Simulator::new(80).unwrap().into_durable();
    assert_eq!(
        refusal(&blank),
        CopiesError::NoValidCopy([Damage::Blank; 2])
    );
    let config = config(2 + MIN_GROUP, 1, 512, Integrity::Off);
    let mut sim = Simulator::new(config.blocks).unwrap();
    format(&mut sim, &config).unwrap();
    let mut image = sim.into_durable();
    for copy in 0..2 {
        image = poke(&image, copy, |b| {
            b[64] |= feature::XATTR as u8;
            reseal(b);
        });
    }
    let error = refusal(&image);
    assert!(matches!(error, CopiesError::Invalid(e) if e.field == Field::IncompatFeatures));
    assert_eq!(header_status(&error), Status::Unsupported);
}
