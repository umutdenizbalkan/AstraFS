// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Version 2 and 3 catalog envelopes. A fixed root selects an ordered prefix
//! of reserved homes. Disk values are never followed as arbitrary pointers.

use super::{CatalogError as Bad, catalog::CRC};
use crate::{
    Block,
    checksum::crc32c,
    journal::{CatalogFormat, JournalLayout, MAX_CATALOG_PAGES},
};

fn root_magic(incremental: bool, grouped: bool) -> &'static [u8; 8] {
    if grouped {
        b"AFSROOT4"
    } else if incremental {
        b"AFSROOT3"
    } else {
        b"AFSROOT2"
    }
}

fn page_magic(incremental: bool, grouped: bool) -> &'static [u8; 8] {
    if grouped {
        b"AFSPAGE4"
    } else if incremental {
        b"AFSPAGE3"
    } else {
        b"AFSPAGE2"
    }
}
const PREFIX: usize = 64;
pub(super) const BODY: usize = CRC - PREFIX;
const FIRST: usize = 128;
fn reference(index: usize, incremental: bool) -> usize {
    FIRST + index * if incremental { 24 } else { 16 }
}

fn put(b: &mut Block, at: usize, n: u64) {
    b[at..at + 8].copy_from_slice(&n.to_le_bytes());
}

fn matches(b: &Block, at: usize, n: u64) -> bool {
    b[at..at + 8] == n.to_le_bytes()
}

fn number(b: &Block, at: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(bytes)
}

fn size(b: &Block, at: usize) -> Result<usize, Bad> {
    usize::try_from(number(b, at)).map_err(|_| Bad::Length)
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
    previous: &[Block],
) -> usize {
    let incremental = layout.catalog_format() == CatalogFormat::Incremental;
    root[..8].copy_from_slice(root_magic(incremental, layout.group().is_some()));
    // Only an active page of the last validated snapshot may be reused.
    // A stale tail left by shrink is never a candidate.
    let previous_count = previous.first().map_or(0, |old| number(old, 104));
    let mut changed = false;
    let count = bytes.div_ceil(BODY);
    let home = layout.metadata_range().start;
    let generation = layout.binding();
    put(root, 96, home);
    put(root, 104, count as u64);
    put(root, 112, bytes as u64);
    put(root, 120, generation);
    for (i, page) in pages[..count].iter_mut().enumerate() {
        page[..8].copy_from_slice(page_magic(incremental, layout.group().is_some()));
        page[8..32].copy_from_slice(&root[8..32]);
        put(page, 32, home);
        put(page, 40, i as u64);
        put(page, 48, used(bytes, i) as u64);
        put(page, 56, generation);
        let at = reference(i, incremental);
        // Compare every persistent byte other than the candidate generation
        // and checksum. Digest equality alone is insufficient for reuse.
        if let Some(old) = previous.get(i + 1)
            && (i as u64) < previous_count
            && page[..8] == old[..8]
            && page[16..CRC] == old[16..CRC]
        {
            page[8..16].copy_from_slice(&old[8..16]);
            page[CRC..].copy_from_slice(&old[CRC..]);
        } else {
            let crc = crc32c(&page[..CRC]).to_le_bytes();
            page[CRC..].copy_from_slice(&crc);
            changed = true;
        }
        if incremental {
            root[at + 16..at + 24].copy_from_slice(&page[8..16]);
        }
        put(root, at, home + i as u64 + 1);
        root[at + 8..at + 12].copy_from_slice(&page[CRC..]);
    }
    if let Some(old) = previous.first()
        && !changed
        && root[16..CRC] == old[16..CRC]
    {
        root[8..16].copy_from_slice(&old[8..16]);
    }
    count
}

// The writer assigns this sequence only to new or changed blocks.
pub(crate) fn published_at(block: &Block, sequence: u64) -> bool {
    matches(block, 8, sequence)
}

/// The envelope and all page destinations have been checked. The namespace
/// is still private until every referenced page and record also passes.
pub(crate) struct Root<'a> {
    pub(super) block: &'a Block,
    pub(super) bytes: usize,
    count: usize,
    incremental: bool,
    grouped: bool,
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
        let incremental = layout.catalog_format() == CatalogFormat::Incremental;
        if &b[..8] != root_magic(incremental, layout.group().is_some()) {
            return Err(Bad::UnsupportedFormat);
        }
        if sequence == 0 || !matches(b, 8, sequence) {
            return Err(Bad::WrongSequence);
        }
        let header = layout.header();
        if b[16..32] != header.volume_id || !matches(b, 120, layout.binding()) {
            return Err(Bad::WrongVolume);
        }
        let home = layout.metadata_range().start;
        if !matches(b, 80, layout.data_range().start)
            || !matches(b, 88, layout.data_range().end)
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
            let at = reference(i, incremental);
            if incremental && !(1..=sequence).contains(&number(b, at + 16)) {
                return Err(Bad::PageReference);
            }
            if !matches(b, at, home + i as u64 + 1) || b[at + 12..at + 16] != [0; 4] {
                return Err(Bad::PageReference);
            }
        }
        if b[reference(count, incremental)..CRC]
            .iter()
            .any(|&v| v != 0)
        {
            return Err(Bad::NonzeroPadding);
        }
        Ok(Self {
            block: b,
            count,
            incremental,
            grouped: layout.group().is_some(),
            bytes,
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }

    pub(crate) fn page_crc(&self, index: usize) -> u32 {
        let at = reference(index, self.incremental) + 8;
        let mut crc = [0; 4];
        crc.copy_from_slice(&self.block[at..at + 4]);
        u32::from_le_bytes(crc)
    }

    pub(crate) fn page_generation(&self, index: usize) -> u64 {
        if self.incremental {
            number(self.block, reference(index, true) + 16)
        } else {
            number(self.block, 8)
        }
    }

    pub(super) fn verify(&self, pages: &[Block]) -> Result<(), Bad> {
        if pages.len() != self.count {
            return Err(Bad::PageReference);
        }
        for (i, page) in pages.iter().enumerate() {
            let expected = self.page_crc(i);
            if page[CRC..] != expected.to_le_bytes() || crc32c(&page[..CRC]) != expected {
                return Err(Bad::BadChecksum);
            }
            let len = used(self.bytes, i);
            if &page[..8] != page_magic(self.incremental, self.grouped)
                || !published_at(page, self.page_generation(i))
                || page[16..32] != self.block[16..32]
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
