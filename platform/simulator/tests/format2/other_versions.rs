// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The reader of `other_versions.txt`: small private images of the retired versions, made
//! once by their own tools. They are input for refusals and nothing else.

use astrafs_core::{BLOCK_SIZE, Block};

/// Name and blocks of each image.
pub fn retired() -> Vec<(&'static str, Vec<Block>)> {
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
