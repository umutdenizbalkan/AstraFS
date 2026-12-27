// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One group on the shared image, behind a bounded cache of metadata blocks.

use super::memory::{Shortage, reserve, table};
use crate::Image;
use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, ReadBlocks, SharedReadBlocks, format2::layout::GroupLayout,
};
use std::{
    io,
    ops::Range,
    sync::{Arc, Mutex, PoisonError},
};

const SHARDS: u64 = 16;
const WAYS: usize = 4;

/// Metadata blocks by address, in sets of four with the longest unused one to
/// go first.
///
/// Whoever reads through it holds the group's lock, and whoever writes holds it
/// alone. So a read that missed cannot bring an old block back after a write.
pub(super) struct Cache {
    shards: Vec<Mutex<Shard>>,
    /// Sets in each shard.
    sets: usize,
}

/// One place of a set.
#[derive(Clone, Copy, Default)]
struct Tag {
    /// Address plus one, or 0.
    block: u64,
    /// The time of the last use.
    used: u64,
    /// Index of its page plus one, or 0 before the first use.
    page: usize,
}

struct Shard {
    tags: Vec<Tag>,
    /// Reserved for all places. Each gets its page at its first use, so memory that
    /// nobody uses is not touched.
    pages: Vec<Block>,
    clock: u64,
}

impl Cache {
    pub fn new(bytes: u64) -> Result<Self, Shortage> {
        let slots = bytes / BLOCK_SIZE as u64;
        let sets = (slots / SHARDS) as usize / WAYS;
        let mut shards = Vec::new();
        reserve(&mut shards, SHARDS as usize, "the metadata cache")?;
        for _ in 0..SHARDS {
            let mut pages = Vec::new();
            reserve(&mut pages, sets * WAYS, "the metadata cache")?;
            shards.push(Mutex::new(Shard {
                tags: table(sets * WAYS, "the metadata cache", Tag::default)?,
                pages,
                clock: 0,
            }));
        }
        Ok(Self { shards, sets })
    }

    fn with<R>(&self, block: u64, f: impl FnOnce(&mut Shard, Range<usize>) -> R) -> Option<R> {
        if self.sets == 0 {
            return None;
        }
        let shard = &self.shards[(block % SHARDS) as usize];
        let set = (block / SHARDS % self.sets as u64) as usize * WAYS;
        // Every change below is complete before anything can fail.
        let mut shard = shard.lock().unwrap_or_else(PoisonError::into_inner);
        shard.clock += 1;
        Some(f(&mut shard, set..set + WAYS))
    }

    fn get(&self, block: u64, out: &mut Block) -> bool {
        let found = self.with(block, |shard, set| {
            let at = set
                .into_iter()
                .find(|i| shard.tags[*i].block == block + 1)?;
            shard.tags[at].used = shard.clock;
            let page = shard.tags[at].page.checked_sub(1)?;
            out.copy_from_slice(shard.pages.get(page)?);
            Some(())
        });
        found.flatten().is_some()
    }

    fn put(&self, block: u64, data: &Block, only_present: bool) {
        self.with(block, |shard, set| {
            let mut slots = set.clone();
            let present = slots.find(|i| shard.tags[*i].block == block + 1);
            if only_present && present.is_none() {
                return;
            }
            let oldest = set.min_by_key(|i| shard.tags[*i].used);
            if let Some(at) = present.or(oldest) {
                if shard.tags[at].page == 0 {
                    // At most one for each place, so this never allocates.
                    shard.pages.push(*data);
                    shard.tags[at].page = shard.pages.len();
                } else {
                    let page = shard.tags[at].page - 1;
                    shard.pages[page].copy_from_slice(data);
                }
                shard.tags[at].block = block + 1;
                shard.tags[at].used = shard.clock;
            }
        });
    }

    fn forget(&self, block: u64) {
        self.with(block, |shard, set| {
            for at in set {
                if shard.tags[at].block == block + 1 {
                    shard.tags[at].block = 0;
                    shard.tags[at].used = 0;
                }
            }
        });
    }
}

pub(super) struct Disk {
    image: Image,
    cache: Arc<Cache>,
    group: GroupLayout,
}

impl Disk {
    pub fn new(image: Image, cache: Arc<Cache>, group: GroupLayout) -> Self {
        Self {
            image,
            cache,
            group,
        }
    }

    pub fn share(&self) -> Self {
        Self {
            image: self.image.share(),
            cache: Arc::clone(&self.cache),
            group: self.group,
        }
    }
}

impl ReadBlocks for Disk {
    type Error = io::Error;

    fn requires_reopen(&self) -> bool {
        self.image.requires_reopen()
    }

    fn capacity(&mut self) -> io::Result<u64> {
        self.image.capacity()
    }

    fn read(&mut self, block: u64, out: &mut Block) -> io::Result<()> {
        // A recovery reads each block of the ring once, and the mount never again. In the
        // cache they would only take the place of metadata.
        if self.group.ring_index(block).is_some() {
            return self.image.read_shared(block, out);
        }
        if self.cache.get(block, out) {
            return Ok(());
        }
        self.image.read_shared(block, out)?;
        self.cache.put(block, out, false);
        Ok(())
    }

    /// The kernel keeps file contents already.
    fn read_file_block(&mut self, block: u64, out: &mut Block) -> io::Result<()> {
        self.image.read_shared(block, out)
    }
}

impl BlockDevice for Disk {
    fn write(&mut self, block: u64, data: &Block) -> io::Result<()> {
        // No write may leave the group.
        if !self.group.contains(block) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write outside the storage group",
            ));
        }
        let result = self.image.write(block, data);
        match result {
            Ok(()) => self.cache.put(block, data, true),
            Err(_) => self.cache.forget(block),
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.image.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use astrafs_core::format2::layout::Layout;

    fn page(value: u64) -> Block {
        let mut page = [0; BLOCK_SIZE];
        page[..8].copy_from_slice(&value.to_le_bytes());
        page
    }

    #[test]
    fn the_cache_is_bounded_and_never_old() {
        let cache = Cache::new(256 * BLOCK_SIZE as u64).unwrap();
        assert_eq!(cache.shards.len() * cache.sets * WAYS, 256);
        let mut out = page(9);
        for block in 0..5_000 {
            assert!(!cache.get(block, &mut out));
            cache.put(block, &page(block), false);
            assert!(cache.get(block, &mut out) && out == page(block));
        }
        let kept: Vec<_> = (0..5_000).filter(|b| cache.get(*b, &mut out)).collect();
        assert_eq!(kept, (4_744..5_000).collect::<Vec<_>>());
        // A write changes a block that is here and brings in no other.
        cache.put(4_999, &page(1), true);
        cache.put(7, &page(1), true);
        // 5,000 blocks have been here, and no place has taken a second page.
        for shard in &cache.shards {
            let shard = shard.lock().unwrap();
            assert_eq!((shard.pages.len(), shard.pages.capacity()), (16, 16));
        }
        assert!(cache.get(4_999, &mut out) && out == page(1));
        assert!(!cache.get(7, &mut out));
        cache.forget(4_999);
        assert!(!cache.get(4_999, &mut out));
    }

    #[test]
    fn no_cache_is_a_cache() {
        let cache = Cache::new(0).unwrap();
        cache.put(1, &page(1), false);
        assert!(!cache.get(1, &mut page(0)));
    }

    /// The ring goes around the cache in both directions. Everything else goes through it.
    #[test]
    fn the_ring_leaves_the_cache_alone() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(2_000, 1, 512).unwrap();
        let group = layout.group(0).unwrap();
        let image = Image::create(dir.path().join("image"), 2_000).unwrap();
        let cache = Arc::new(Cache::new(16 << 20).unwrap());
        let mut disk = Disk::new(image, Arc::clone(&cache), group);
        let mut out = page(0);
        for block in group.start()..group.end() {
            disk.write(block, &page(block)).unwrap();
            disk.read(block, &mut out).unwrap();
            assert!(out == page(block));
            disk.write(block, &page(block + 1)).unwrap();
            disk.read(block, &mut out).unwrap();
            assert!(out == page(block + 1));
        }
        let kept = (group.start()..group.end()).filter(|b| cache.get(*b, &mut out));
        let outside = (group.start()..group.end()).filter(|b| group.ring_index(*b).is_none());
        assert!(kept.eq(outside));
        for block in [group.start() - 1, group.end()] {
            assert!(disk.write(block, &out).is_err());
        }
    }
}
