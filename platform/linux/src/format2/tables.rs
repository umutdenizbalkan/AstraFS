// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The two tables of a mounted group that follow the kernel: its open references, and the
//! removed inodes that it still knows.
//!
//! Both have their full size from the start of the mount. Nothing after that allocates, so
//! an entry can never fail to fit behind a change that is durable already, and giving
//! something back cannot fail at all.

use super::memory::{Shortage, reserve, table};
use astrafs_core::format2::opens::Handle;
use fuser::FileAttr;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

/// An open reference of the kernel.
#[derive(Debug)]
pub(super) enum Open {
    Inode(Handle),
    /// A directory that was removed before the open.
    Nothing,
}

struct Slot {
    /// Its number for the kernel: the index, and another multiple of the size of the table
    /// at each use. Never 0, and never the same twice. A place whose next number would not
    /// fit in 64 bits is never used again.
    number: u64,
    open: Option<Open>,
    /// While it is free: the next free one plus one, or 0.
    next: u32,
}

/// Open references by number.
pub(super) struct Handles {
    slots: Vec<Slot>,
    /// The first free slot plus one, or 0.
    free: u32,
    used: usize,
    /// Places without another number.
    spent: usize,
    limit: usize,
}

impl Handles {
    /// For as many references, and one more for a truncate by name while all are in use.
    pub fn new(limit: usize) -> Result<Self, Shortage> {
        let mut slots = Vec::new();
        reserve(&mut slots, limit + 1, "open references")?;
        Ok(Self {
            slots,
            free: 0,
            used: 0,
            spent: 0,
            limit,
        })
    }

    /// Whether the kernel has all that it can have. While this is false, [`Self::add`] works
    /// twice: for the kernel, and for a truncate by name.
    pub const fn is_full(&self) -> bool {
        self.used + self.spent >= self.limit
    }

    fn size(&self) -> u64 {
        self.limit as u64 + 1
    }

    /// `open` comes back if there is no place.
    pub fn add(&mut self, open: Open) -> Result<u64, Open> {
        let at = match (self.free as usize).checked_sub(1) {
            Some(at) => at,
            None if self.slots.len() <= self.limit => {
                let at = self.slots.len();
                self.slots.push(Slot {
                    number: self.size() + at as u64,
                    open: None,
                    next: 0,
                });
                at
            }
            None => return Err(open),
        };
        let slot = &mut self.slots[at];
        self.free = slot.next;
        slot.open = Some(open);
        self.used += 1;
        Ok(slot.number)
    }

    fn at(&self, number: u64) -> usize {
        (number % self.size()) as usize
    }

    pub fn get(&self, number: u64) -> Option<&Open> {
        let slot = self.slots.get(self.at(number))?;
        slot.open.as_ref().filter(|_| slot.number == number)
    }

    pub fn get_mut(&mut self, number: u64) -> Option<&mut Open> {
        let at = self.at(number);
        let slot = self.slots.get_mut(at)?;
        slot.open.as_mut().filter(|_| slot.number == number)
    }

    pub fn remove(&mut self, number: u64) -> Option<Open> {
        self.get(number)?;
        let (at, size) = (self.at(number), self.size());
        let slot = &mut self.slots[at];
        // Around the end of the numbers a place would get those of another one.
        match slot.number.checked_add(size) {
            Some(number) => {
                slot.number = number;
                slot.next = self.free;
                self.free = at as u32 + 1;
            }
            None => self.spent += 1,
        }
        self.used -= 1;
        slot.open.take()
    }

    /// An empty table whose places have only so many numbers left, as after a very long time.
    /// Places without an entry in `left` have not been used.
    #[cfg(test)]
    pub fn aged(limit: usize, left: &[u64]) -> Self {
        let mut handles = Self::new(limit).unwrap();
        let size = handles.size();
        for (at, left) in left.iter().enumerate() {
            // The last number of this place, and so many steps before it.
            let last = u64::MAX - (u64::MAX - at as u64) % size;
            let Some(back) = left.checked_sub(1) else {
                handles.spent += 1;
                handles.slots.push(Slot {
                    number: last,
                    open: None,
                    next: 0,
                });
                continue;
            };
            handles.slots.push(Slot {
                number: last - back * size,
                open: None,
                next: handles.free,
            });
            handles.free = at as u32 + 1;
        }
        handles
    }
}

struct Entry {
    attr: FileAttr,
    /// The next entry with the same hash plus one, or 0.
    next: u32,
}

/// Removed inodes that the kernel may still ask about, for example the working directory of
/// a process. Bounded: the oldest goes first.
pub(super) struct Removed {
    /// In order of removal, as a ring. `None` was forgotten and waits for its turn.
    entries: Vec<Option<Entry>>,
    /// The entry that goes next once all are there.
    oldest: usize,
    /// The first entry of each hash plus one, or 0.
    heads: Vec<u32>,
    limit: usize,
    /// How many there are, for the callbacks.
    pub count: Arc<AtomicUsize>,
}

impl Removed {
    pub fn new(limit: usize) -> Result<Self, Shortage> {
        let mut entries = Vec::new();
        reserve(&mut entries, limit, "removed inodes")?;
        Ok(Self {
            entries,
            oldest: 0,
            heads: table(limit, "removed inodes", u32::default)?,
            limit,
            count: Arc::default(),
        })
    }

    /// Inode numbers rise one by one, so they spread without a hash function.
    fn head(&self, number: u64) -> usize {
        (number % self.heads.len() as u64) as usize
    }

    fn find(&self, number: u64) -> Option<usize> {
        if self.heads.is_empty() {
            return None;
        }
        let mut link = self.heads[self.head(number)];
        while let Some(at) = (link as usize).checked_sub(1) {
            let entry = self.entries[at].as_ref()?;
            if entry.attr.ino.0 == number {
                return Some(at);
            }
            link = entry.next;
        }
        None
    }

    pub fn get(&self, number: u64) -> Option<&FileAttr> {
        let entry = self.entries[self.find(number)?].as_ref();
        entry.map(|entry| &entry.attr)
    }

    /// Take one out of its list. Its place stays empty.
    fn drop_at(&mut self, at: usize) {
        let Some(gone) = self.entries[at].take() else {
            return;
        };
        let head = self.head(gone.attr.ino.0);
        let me = at as u32 + 1;
        if self.heads[head] == me {
            self.heads[head] = gone.next;
        } else {
            let mut link = self.heads[head];
            while let Some(before) = (link as usize).checked_sub(1) {
                let Some(entry) = &mut self.entries[before] else {
                    break;
                };
                if entry.next == me {
                    entry.next = gone.next;
                    break;
                }
                link = entry.next;
            }
        }
        self.count.fetch_sub(1, Ordering::Release);
    }

    pub fn add(&mut self, mut attr: FileAttr) {
        if self.limit == 0 {
            return;
        }
        attr.nlink = 0;
        attr.blocks = 0;
        let number = attr.ino.0;
        if let Some(at) = self.find(number) {
            // A removed directory whose last reference has gone keeps its place.
            if let Some(entry) = &mut self.entries[at] {
                entry.attr = attr;
            }
            return;
        }
        let at = if self.entries.len() < self.limit {
            self.entries.push(None);
            self.entries.len() - 1
        } else {
            let at = self.oldest;
            self.oldest = (at + 1) % self.limit;
            self.drop_at(at);
            at
        };
        let head = self.head(number);
        self.entries[at] = Some(Entry {
            attr,
            next: self.heads[head],
        });
        self.heads[head] = at as u32 + 1;
        self.count.fetch_add(1, Ordering::Release);
    }

    pub fn forget(&mut self, number: u64) {
        if let Some(at) = self.find(number) {
            self.drop_at(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuser::{FileType, INodeNo};
    use std::{
        collections::{BTreeSet, VecDeque},
        time::UNIX_EPOCH,
    };

    fn attr(number: u64, size: u64) -> FileAttr {
        FileAttr {
            ino: INodeNo(number),
            size,
            blocks: 9,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::Directory,
            perm: 0o700,
            nlink: 2,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    /// A small generator with a fixed seed.
    fn random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// The place and the size of an allocation. Neither changes without an allocation.
    fn store<T>(v: &Vec<T>) -> (*const T, usize) {
        (v.as_ptr(), v.capacity())
    }

    #[test]
    fn references_have_unique_numbers_and_a_fixed_store() {
        for limit in [1, 2, 7, 64] {
            let mut handles = Handles::new(limit).unwrap();
            let before = store(&handles.slots);
            assert!(before.1 > limit);
            let (mut live, mut ever) = (Vec::new(), BTreeSet::new());
            let mut state = 88 + limit as u64;
            for _ in 0..20_000 {
                assert_eq!(handles.is_full(), live.len() >= limit);
                if random(&mut state).is_multiple_of(2) {
                    match handles.add(Open::Nothing) {
                        Ok(number) => {
                            assert!(number != 0 && ever.insert(number));
                            live.push(number);
                        }
                        Err(Open::Nothing) => assert_eq!(live.len(), limit + 1),
                        Err(open) => panic!("{open:?}"),
                    }
                } else if !live.is_empty() {
                    let at = random(&mut state) as usize % live.len();
                    let number = live.swap_remove(at);
                    assert!(handles.get(number).is_some());
                    assert!(handles.get_mut(number).is_some());
                    assert!(handles.remove(number).is_some());
                    assert!(handles.get(number).is_none());
                    assert!(handles.get_mut(number).is_none());
                    assert!(handles.remove(number).is_none());
                }
                assert!(live.iter().all(|n| handles.get(*n).is_some()));
            }
            assert!(handles.get(0).is_none() && handles.get(u64::MAX).is_none());
            assert_eq!(store(&handles.slots), before);
        }
    }

    /// The case of the review: three places, and the last number of the first one.
    #[test]
    fn a_number_never_wraps_into_another_place() {
        let mut handles = Handles::aged(2, &[1]);
        assert_eq!(handles.size(), 3);
        assert_eq!(handles.add(Open::Nothing).unwrap(), u64::MAX);
        assert!(handles.get(u64::MAX).is_some());
        assert!(handles.remove(u64::MAX).is_some());
        assert_eq!((handles.spent, handles.used), (1, 0));
        assert!(handles.get(u64::MAX).is_none() && handles.remove(u64::MAX).is_none());
        // The others go on, and nobody gets 0 or a number of this place.
        assert_eq!(handles.add(Open::Nothing).unwrap(), 4);
        assert!(handles.is_full());
        assert_eq!(handles.add(Open::Nothing).unwrap(), 5);
        assert!(handles.add(Open::Nothing).is_err());
    }

    /// Use up tables of several sizes, with powers of two among them. Each number is given
    /// out once and leads to its place, stale ones lead nowhere, and the count of the
    /// references that are left is right at every step.
    #[test]
    fn a_table_without_numbers_is_full() {
        for limit in [1, 2, 3, 4, 6, 7, 15, 16] {
            let size = limit + 1;
            for seed in 1..40 {
                let mut state = seed * 7919;
                let left: Vec<_> = (0..size).map(|_| random(&mut state) % 5).collect();
                let mut handles = Handles::aged(limit, &left);
                let mut total: u64 = left.iter().sum();
                let mut places = left.clone();
                let (mut live, mut stale) = (Vec::<u64>::new(), vec![0]);
                let mut ever = BTreeSet::new();
                let store = store(&handles.slots);
                while total != 0 || !live.is_empty() {
                    // Out of use and with a number left.
                    let usable = (0..size).filter(|at| {
                        let used = live.iter().any(|n| *n as usize % size == *at);
                        // `places` counts the numbers that have not been given back.
                        places[*at] != 0 && !used
                    });
                    let usable = usable.count();
                    let mortal = places.iter().filter(|n| **n == 0).count();
                    assert_eq!(handles.is_full(), live.len() + mortal >= limit);
                    assert!(handles.is_full() || usable >= 2);
                    if usable != 0 && !random(&mut state).is_multiple_of(3) {
                        let number = handles.add(Open::Nothing).unwrap();
                        assert!(number != 0 && ever.insert(number));
                        live.push(number);
                        total -= 1;
                    } else if live.is_empty() {
                        continue;
                    } else {
                        assert!(usable != 0 || handles.add(Open::Nothing).is_err());
                        let number = live.swap_remove(random(&mut state) as usize % live.len());
                        assert!(handles.remove(number).is_some());
                        places[number as usize % size] -= 1;
                        stale.push(number);
                    }
                    assert!(live.iter().all(|n| handles.get(*n).is_some()));
                    for number in &stale {
                        assert!(handles.get(*number).is_none());
                        assert!(handles.get_mut(*number).is_none());
                        assert!(handles.remove(*number).is_none());
                    }
                }
                assert_eq!((handles.used, handles.spent), (0, size));
                assert!(handles.is_full() && handles.add(Open::Nothing).is_err());
                assert_eq!(self::store(&handles.slots), store);
            }
        }
    }

    /// Against the plain description: a queue of numbers in the order of their removal,
    /// where a forgotten one keeps its place until its turn.
    #[test]
    fn the_oldest_removed_inode_goes_first() {
        for limit in [0, 1, 2, 5, 32] {
            let mut removed = Removed::new(limit).unwrap();
            let before = (store(&removed.entries), store(&removed.heads));
            let mut queue: VecDeque<Option<(u64, u64)>> = VecDeque::new();
            let mut state = 5 + limit as u64;
            for step in 0..20_000 {
                let number = 2 + random(&mut state) % (3 * limit as u64 + 4);
                let known = queue.iter().position(|e| e.is_some_and(|e| e.0 == number));
                if random(&mut state).is_multiple_of(3) {
                    removed.forget(number);
                    if let Some(at) = known {
                        queue[at] = None;
                    }
                } else {
                    removed.add(attr(number, step));
                    match known {
                        Some(at) => queue[at] = Some((number, step)),
                        None if limit != 0 => {
                            if queue.len() == limit {
                                queue.pop_front();
                            }
                            queue.push_back(Some((number, step)));
                        }
                        None => {}
                    }
                }
                for (number, size) in queue.iter().flatten() {
                    let found = removed.get(*number).unwrap();
                    assert_eq!((found.size, found.nlink, found.blocks), (*size, 0, 0));
                }
                let count = queue.iter().flatten().count();
                assert_eq!(removed.count.load(Ordering::Relaxed), count);
                let numbers = 0..3 * limit as u64 + 9;
                let found = numbers.filter(|n| removed.get(*n).is_some());
                assert_eq!(found.count(), count);
            }
            assert_eq!((store(&removed.entries), store(&removed.heads)), before);
        }
    }
}
