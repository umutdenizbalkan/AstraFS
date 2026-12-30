// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Images that are no usable volume of format 2, and what the commands say to each. Used
//! by the offline tests and by those of the mount.

use crate::{golden, other_versions::retired};

const B: usize = 4096;

pub struct Case {
    pub name: String,
    pub image: Vec<u8>,
    /// Exit code of `astrafs check`. That of `fsck.astrafs` is the same for both, 4 and 8.
    pub code: i32,
    /// How the line of the check begins.
    pub check: String,
    /// What the refused mount says.
    pub mount: String,
}

/// CRC32C, one bit at a time.
pub fn crc(bytes: &[u8]) -> u32 {
    let step = |crc: u32, byte: &u8| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(crc & 1))
        })
    };
    !bytes.iter().fold(!0, step)
}

/// Change header copy `copy` of an image and give it a good checksum again.
pub fn sealed(image: &mut [u8], copy: usize, change: impl FnOnce(&mut [u8])) {
    let block = &mut image[copy * B..][..B];
    change(block);
    let sum = crc(&block[..B - 4]).to_le_bytes();
    block[B - 4..].copy_from_slice(&sum);
}

/// A good volume with both copies of its header.
pub fn good() -> Vec<u8> {
    golden("fresh")
}

pub fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    let mut add = |name: &str, image: Vec<u8>, code, check: &str, mount: &str| {
        cases.push(Case {
            name: name.into(),
            image,
            code,
            check: check.into(),
            mount: mount.into(),
        });
    };
    let other = |version: u32| {
        (
            format!("status=unsupported version={version} supported=2\n"),
            format!("the header has version {version}. This program supports only version 2"),
        )
    };
    let version = |v: u32| move |b: &mut [u8]| b[8..12].copy_from_slice(&v.to_le_bytes());
    let old: Vec<_> = retired()
        .into_iter()
        .map(|(name, blocks)| (name, blocks.concat()))
        .collect();
    for (name, image) in &old {
        let found = u32::from(*name == "grouped");
        assert_eq!(image[8..12], found.to_le_bytes(), "{name}");
        let (check, mount) = other(found);
        add(name, image.clone(), 8, &check, &mount);
        // The other copy alone says the same.
        let mut half = image.clone();
        half[..B].fill(0);
        add(&format!("half {name}"), half, 8, &check, &mount);
    }
    for unknown in [3, u32::MAX] {
        let mut image = good();
        for copy in 0..2 {
            sealed(&mut image, copy, version(unknown));
        }
        let (check, mount) = other(unknown);
        add(&format!("version {unknown}"), image, 8, &check, &mount);
    }
    let mut features = good();
    for copy in 0..2 {
        sealed(&mut features, copy, |b| b[64] |= 1 << 1);
    }
    let refused = "cannot open the volume: ";
    let feature = "status=unsupported format=2 header=Invalid(";
    add("feature", features, 8, feature, refused);

    let blank = vec![0; good().len()];
    let line = "status=corrupt cause=blank_image\n";
    add("blank", blank, 4, line, "the image is blank");
    let mut damaged = good();
    let mut half = good();
    for copy in 0..2 {
        damaged[copy * B + 300] ^= 1;
    }
    let line = "status=corrupt format=2 header=NoValidCopy(";
    add("damaged", damaged, 4, line, refused);
    half[..B].fill(0);
    half[B + 300] ^= 1;
    add("blank and damaged", half, 4, line, refused);

    // One good copy of each version. Nobody can say which one is the volume.
    let line = "status=corrupt format=2 header=Invalid(";
    for (name, image) in &old {
        for copy in 0..2 {
            let mut mixed = good();
            mixed[copy * B..][..B].copy_from_slice(&image[copy * B..][..B]);
            add(&format!("{name} at {copy}"), mixed, 4, line, refused);
        }
    }
    for copy in 0..2 {
        let mut mixed = good();
        sealed(&mut mixed, copy, version(3));
        add(&format!("version 3 at {copy}"), mixed, 4, line, refused);
        let mut two = good();
        sealed(&mut two, copy, |b| b[24] ^= 1);
        let line = "status=corrupt format=2 header=Contradictory";
        add(&format!("contradiction at {copy}"), two, 4, line, refused);
    }
    cases
}
