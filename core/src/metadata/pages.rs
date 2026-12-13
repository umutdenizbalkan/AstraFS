// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Version 2 catalog envelopes. A fixed root selects an ordered prefix
//! of reserved homes. Disk values are never followed as arbitrary pointers.

use super::{CatalogError as Bad, catalog::CRC};
use crate::{
    Block,
    checksum::crc32c,
    journal::{JournalLayout, MAX_CATALOG_PAGES},
};

pub(super) const ROOT: &[u8; 8] = b"AFSROOT2";
const PAGE: &[u8; 8] = b"AFSPAGE2";
const PREFIX: usize = 64;
pub(super) const BODY: usize = CRC - PREFIX;
const FIRST: usize = 128;
const WIDTH: usize = 16;

fn put(b: &mut Block, at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}

fn matches(b: &Block, at: usize, n: u64) -> bool {
    b[at..at + 8] == n.to_le_bytes()
}

fn size(b: &Block, at: usize) -> Result<usize, Bad> {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&b[at..at + 8]);
    usize::try_from(u64::from_le_bytes(bytes)).map_err(|_| Bad::Length)
}

pub(super) fn body(page: &Block) -> &[u8] {
    &page[PREFIX..CRC]
}

pub(super) fn body_mut(page: &mut Block) -> &mut [u8] {
    &mut page[PREFIX..CRC]
}

fn used(bytes: usize, index: usize) -> usize {
    // count == ceil(bytes / BODY) and index < count.
    (bytes - index * BODY).min(BODY)
}

pub(super) fn finish(
    layout: JournalLayout,
    root: &mut Block,
    pages: &mut [Block],
    bytes: usize,
) -> usize {
    let count = bytes.div_ceil(BODY);
    let home = layout.metadata_range().start;
    let generation = layout.header().generation.get();
    put(root, 96, home);
    put(root, 104, count as u64);
    put(root, 112, bytes as u64);
    put(root, 120, generation);
    for (i, page) in pages[..count].iter_mut().enumerate() {
        page[..8].copy_from_slice(PAGE);
        page[8..32].copy_from_slice(&root[8..32]);
        put(page, 32, home);
        put(page, 40, i as u64);
        put(page, 48, used(bytes, i) as u64);
        put(page, 56, generation);
        let crc = crc32c(&page[..CRC]).to_le_bytes();
        page[CRC..].copy_from_slice(&crc);
        let at = FIRST + WIDTH * i;
        put(root, at, home + i as u64 + 1);
        root[at + 8..at + 12].copy_from_slice(&crc);
    }
    count
}

/// The envelope and all page destinations have been checked. The namespace
/// is still private until every referenced page and record also passes.
pub(crate) struct Root<'a> {
    pub(super) block: &'a Block,
    pub(super) bytes: usize,
    count: usize,
}

impl<'a> Root<'a> {
    pub(crate) fn parse(
        layout: JournalLayout,
        sequence: u64,
        expected_crc: u32,
        b: &'a Block,
    ) -> Result<Self, Bad> {
        if b.iter().all(|&v| v == 0) {
            return Err(Bad::Missing);
        }
        if crc32c(&b[..CRC]) != expected_crc || b[CRC..] != expected_crc.to_le_bytes() {
            return Err(Bad::BadChecksum);
        }
        if &b[..8] != ROOT {
            return Err(Bad::UnsupportedFormat);
        }
        if sequence == 0 || !matches(b, 8, sequence) {
            return Err(Bad::WrongSequence);
        }
        let header = layout.header();
        if b[16..32] != header.volume_id || !matches(b, 120, header.generation.get()) {
            return Err(Bad::WrongVolume);
        }
        let home = layout.metadata_range().start;
        if !matches(b, 80, layout.data_range().start)
            || !matches(b, 88, header.geometry.blocks())
            || !matches(b, 96, home)
        {
            return Err(Bad::WrongGeometry);
        }
        let count = size(b, 104)?;
        let bytes = size(b, 112)?;
        if !(1..=MAX_CATALOG_PAGES).contains(&count) || count != bytes.div_ceil(BODY) {
            return Err(Bad::Length);
        }
        for i in 0..count {
            let at = FIRST + WIDTH * i;
            if !matches(b, at, home + i as u64 + 1) || b[at + 12..at + 16] != [0; 4] {
                return Err(Bad::PageReference);
            }
        }
        if b[FIRST + count * WIDTH..CRC].iter().any(|&v| v != 0) {
            return Err(Bad::NonzeroPadding);
        }
        Ok(Self {
            block: b,
            count,
            bytes,
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }

    pub(super) fn verify(&self, pages: &[Block]) -> Result<(), Bad> {
        if pages.len() != self.count {
            return Err(Bad::PageReference);
        }
        for (i, page) in pages.iter().enumerate() {
            let at = FIRST + WIDTH * i;
            let expected = &self.block[at + 8..at + 12];
            if &page[CRC..] != expected || crc32c(&page[..CRC]).to_le_bytes() != *expected {
                return Err(Bad::BadChecksum);
            }
            let len = used(self.bytes, i);
            if &page[..8] != PAGE
                || page[8..32] != self.block[8..32]
                || page[32..40] != self.block[96..104]
                || !matches(page, 40, i as u64)
                || !matches(page, 48, len as u64)
                || page[56..64] != self.block[120..128]
            {
                return Err(Bad::PageReference);
            }
            if body(page)[len..].iter().any(|&v| v != 0) {
                return Err(Bad::NonzeroPadding);
            }
        }
        Ok(())
    }
}

pub(crate) enum Snapshot<'a> {
    Compact(&'a Block),
    Paged(Root<'a>, &'a [Block]),
}
