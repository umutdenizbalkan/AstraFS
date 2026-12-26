// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The golden images in `platform/simulator/tests/golden`. They are made again and
//! compared byte for byte, then read by the checker and by the raw-block reader.
//!
//! To write them after a change of the format:
//!
//! ```text
//! ASTRAFS_GOLDEN_WRITE=1 cargo test --release -p astrafs-simulator \
//!     --test format2_fsck golden::
//! ```
//!
//! The reports beside them come from `astrafs check --data`, in
//! `platform/linux/tests/format2_check.rs`.

use crate::{
    gallery::{GALLERY, Piece},
    pack::{pack, sha256, unpack},
    rig::peek,
    world::{check, recovered, state_of},
};
use astrafs_core::{ReadBlocks, format2::fsck::Status};
use astrafs_simulator::{Image, Simulator};
use std::{fs, path::PathBuf};

pub fn folder() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden"))
}

/// All bytes of an image.
pub fn bytes(image: &Image) -> Vec<u8> {
    let blocks = Simulator::reopen(image.clone()).capacity().unwrap();
    (0..blocks).flat_map(|b| peek(image, b)).collect()
}

fn made_again(piece: &Piece) {
    let (image, ctx) = (piece.make)();
    let whole = bytes(&image);
    let packed = pack(&whole);
    assert!(unpack(&packed) == whole);
    let path = folder().join(format!("{}.gold", piece.name));
    let sum = folder().join(format!("{}.sha256", piece.name));
    let line = format!("{}\n", sha256(&whole));
    if std::env::var_os("ASTRAFS_GOLDEN_WRITE").is_some() {
        fs::create_dir_all(folder()).unwrap();
        fs::write(&path, &packed).unwrap();
        fs::write(&sum, &line).unwrap();
    }
    println!(
        "GOLDEN,{},blocks={},stored={}",
        piece.name,
        whole.len() / 4096,
        packed.len()
    );
    assert!(fs::read(&path).unwrap() == packed, "{} differs", piece.name);
    assert_eq!(fs::read_to_string(&sum).unwrap(), line);

    let (report, found) = check::check_data(&image);
    assert!(found.codes().is_empty(), "{:#?}", found.all);
    if piece.at_rest {
        assert_eq!(report.status(), Status::Clean);
        state_of(&image, &ctx);
    } else {
        assert_eq!(report.status(), Status::ReplayRequired);
    }
    // What the checker saw without a write is what recovery makes.
    let mut image = image;
    for group in &found.groups {
        let choice = astrafs_core::format2::mkfs::open(&mut check::still(&image)).unwrap();
        let id = group.group.id();
        let ctx = astrafs_core::format2::Context::new(choice.decoded(), id).unwrap();
        image = recovered(&image, &ctx).1;
        let after = check::check_data(&image).1.groups[id as usize - 1];
        let seen = |r: &astrafs_core::format2::fsck::GroupReport| {
            [
                r.newest,
                r.inodes,
                r.directories,
                r.files,
                r.entries,
                r.orphans,
                r.items,
                r.data_blocks,
                r.tree_blocks,
                r.free_blocks,
            ]
        };
        assert_eq!(seen(group), seen(&after), "group {id}");
        assert!(!after.replay());
    }
}

macro_rules! golden {
    ($($name:ident $index:literal,)*) => {
        $(#[test]
        fn $name() {
            made_again(&GALLERY[$index]);
        })*
        #[test]
        fn every_piece_has_a_test() {
            assert_eq!(GALLERY.len(), [$($index),*].len());
            assert!([$($index),*].into_iter().eq(0..GALLERY.len()));
        }
    };
}

golden! {
    fresh 0,
    filled_plain 1,
    filled_digests 2,
    filled_data_check 3,
    pending_plain 4,
    pending_digests 5,
    pending_data_check 6,
    orphans 7,
    groups 8,
    sparse_trees 9,
    symlinks 10,
}

/// The digests of the standard, and the ends of the padding.
#[test]
fn sha256_vectors() {
    assert_eq!(
        sha256(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}
