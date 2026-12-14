// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Independent checks on freshly decoded, private recovery tables.

use super::{CatalogError as Bad, InodeId, InodeKind, Metadata, RecoveryLimits};
use crate::journal::{Accounting, JournalLayout};

impl<const N: usize> Metadata<'_, N> {
    /// Consume the private snapshot. Physical sorting below destroys the
    /// normal file/logical ordering. No live session may retain these tables.
    pub(crate) fn check(mut self, layout: JournalLayout) -> Result<Accounting, Bad> {
        let mut totals = Accounting::default();
        self.walk_namespace(&mut totals)?;
        self.check_partition(layout.data_range(), &mut totals)?;
        Ok(totals)
    }

    // Recovery checks parent chains. Start at root instead, visit each
    // directory once, and count only names reached from a visible directory.
    fn walk_namespace(&self, totals: &mut Accounting) -> Result<(), Bad> {
        const MAX: usize = RecoveryLimits::PAGED.inodes;
        const _: () = assert!(MAX <= u16::MAX as usize);
        let mut queue = [0u16; MAX];
        let mut links = [0u16; MAX];
        // Recovery packs slots in ascending ID order with root in slot zero.
        let count = self.inode_count();
        if !(1..=MAX).contains(&count) || self.slot(InodeId::ROOT) != Ok(0) {
            return Err(Bad::Inode);
        }
        links[0] = 1;
        totals.directories = 1;
        let mut head = 0;
        while head < totals.directories {
            let parent = self.record(queue[head] as usize).id;
            head += 1;
            for entry in self.entries(parent).map_err(|_| Bad::Parent)? {
                let slot = self.slot(entry.target()).map_err(|_| Bad::Reference)?;
                let n = links[..count].get_mut(slot).ok_or(Bad::Reference)?;
                *n = n.checked_add(1).ok_or(Bad::Links)?;
                totals.entries += 1;
                match self.record(slot).kind {
                    InodeKind::File => totals.files += usize::from(*n == 1),
                    InodeKind::Directory { parent: recorded } => {
                        if recorded != Some(parent) {
                            return Err(Bad::Parent);
                        }
                        if *n != 1 || totals.directories >= count {
                            return Err(Bad::DirectoryCycle);
                        }
                        queue[totals.directories] = slot as u16;
                        totals.directories += 1;
                    }
                }
            }
        }
        if totals.files + totals.directories != count || totals.entries != self.entries.len {
            return Err(Bad::Reference);
        }
        for (slot, &incoming) in links[..count].iter().enumerate() {
            if incoming == 0 || self.record(slot).links != u64::from(incoming) {
                return Err(Bad::Links);
            }
        }
        Ok(())
    }

    // Recovery checks overlap pairwise and adds lengths. Independently
    // merge the two streams by physical address. Every run must start
    // exactly where its predecessor ended, including across owners.
    fn check_partition(
        &mut self,
        data: core::ops::Range<u64>,
        totals: &mut Accounting,
    ) -> Result<(), Bad> {
        let mut cursor = data.start;
        let mut free_blocks = 0;
        let mut free = self.free.free_extents().peekable();
        let runs = &mut self.mappings.slots[..self.mappings.len];
        runs.sort_unstable_by_key(|run| run.map(|m| m.physical().start()));
        let mut allocated = runs.iter().flatten().map(|m| m.physical()).peekable();
        while free.peek().is_some() || allocated.peek().is_some() {
            let run = if let Some(run) =
                free.next_if(|f| allocated.peek().is_none_or(|a| f.start() < a.start()))
            {
                totals.free_runs += 1;
                free_blocks += run.blocks();
                run
            } else {
                let run = allocated.next().ok_or(Bad::Mapping)?;
                totals.mappings += 1;
                totals.allocated_blocks += run.blocks();
                run
            };
            if run.start() < cursor {
                return Err(Bad::PhysicalOverlap);
            }
            if run.start() != cursor || run.end() > data.end {
                return Err(Bad::Partition);
            }
            cursor = run.end();
        }
        if cursor != data.end
            || free_blocks != self.free.free_blocks()
            || totals.mappings != self.mappings.len
        {
            return Err(Bad::Partition);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Extent, Geometry, InodeSlot, TreePage};

    // Isolate the second pass. On disk the decoder would normally refuse
    // these inconsistencies before the checker gets a snapshot.
    #[test]
    fn forward_walk_requires_reachable_names_and_matching_counts() {
        let mut pages = [TreePage::<u64, 4>::default()];
        let mut slots = [InodeSlot::default(); 3];
        let mut entries = [None; 2];
        let mut free = [None];
        let mut fs = Metadata::for_empty_volume(
            Geometry::new(8).unwrap(),
            &mut pages,
            &mut slots,
            &mut entries,
            &mut [],
            &mut free,
        )
        .unwrap();
        let dir = fs.create_directory(InodeId::ROOT, b"dir").unwrap();
        let file = fs.create_file(dir, b"x").unwrap();
        let slot = fs.slot(file).unwrap();
        fs.record_mut(slot).links = 2;
        assert_eq!(
            fs.walk_namespace(&mut Accounting::default()),
            Err(Bad::Links)
        );
        fs.record_mut(slot).links = 1;
        fs.entries.erase(0..1);
        assert_eq!(
            fs.walk_namespace(&mut Accounting::default()),
            Err(Bad::Reference)
        );
    }

    #[test]
    fn physical_sweep_detects_a_missing_owner_and_double_ownership() {
        let geometry = Geometry::new(8).unwrap();
        let mut pages = [TreePage::<u64, 4>::default()];
        let mut slots = [InodeSlot::default(); 2];
        let mut names = [None];
        let mut mappings = [None];
        let mut free = [None; 2];
        let mut fs = Metadata::for_empty_volume(
            geometry,
            &mut pages,
            &mut slots,
            &mut names,
            &mut mappings,
            &mut free,
        )
        .unwrap();
        let file = fs.create_file(InodeId::ROOT, b"file").unwrap();
        fs.prepare_allocation(file, 0, 1, 1)
            .unwrap()
            .publish()
            .unwrap();
        let lost = Extent::new(geometry, 4, 1).unwrap();
        fs.free.reserve(lost).unwrap();
        assert_eq!(
            fs.check_partition(geometry.data_range(), &mut Accounting::default()),
            Err(Bad::Partition)
        );
        // Releasing a mapped block balances the total but leaves both an
        // overlap at block 2 and a gap at block 4.
        fs.free
            .release(Extent::new(geometry, 2, 1).unwrap())
            .unwrap();
        assert_eq!(
            fs.check_partition(geometry.data_range(), &mut Accounting::default()),
            Err(Bad::PhysicalOverlap)
        );
    }
}
