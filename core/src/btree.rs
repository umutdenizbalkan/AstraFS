// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Volatile, single-writer B+ tree. Only leaves hold values. Each branch
//! entry stores a child's exact minimum key and its index in the page pool.
//! No page index is a disk block number.

use core::ops::{Bound, RangeBounds};

#[cfg(test)]
mod tests;

const END: usize = usize::MAX;
pub(crate) const DEFAULT_FANOUT: usize = 254;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeError {
    /// Fanout must be even and at least four.
    InvalidFanout,
    /// The pool cannot hold the root or all pages needed for a split.
    OutOfPages,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Free,
    Branch,
    Leaf,
}

/// Caller-owned scratch space. The default page fits in one 4 KiB block of
/// memory. Its Rust representation is private and has no on-disk meaning.
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct TreePage<K = u64, const N: usize = DEFAULT_FANOUT> {
    entries: [(K, u64); N],
    len: usize,
    // Next leaf in key order or next unused page. Branches always use END.
    next: usize,
    kind: Kind,
}

const _: () = assert!(core::mem::size_of::<TreePage>() <= crate::BLOCK_SIZE);

impl<K: Default + Copy, const N: usize> Default for TreePage<K, N> {
    fn default() -> Self {
        Self {
            entries: [(K::default(), 0); N],
            len: 0,
            next: END,
            kind: Kind::Free,
        }
    }
}

impl<K: Ord + Copy, const N: usize> TreePage<K, N> {
    fn items(&self) -> &[(K, u64)] {
        &self.entries[..self.len]
    }

    fn lower(&self, key: K) -> usize {
        self.items().partition_point(|&(k, _)| k < key)
    }

    fn upper(&self, key: K) -> usize {
        self.items().partition_point(|&(k, _)| k <= key)
    }

    fn child(&self, i: usize) -> usize {
        debug_assert!(self.kind == Kind::Branch && i < self.len);
        // Branch payloads are always created from a local usize by link().
        self.entries[i].1 as usize
    }

    fn insert_at(&mut self, i: usize, entry: (K, u64)) {
        debug_assert!(i <= self.len && self.len < N);
        self.entries.copy_within(i..self.len, i + 1);
        self.entries[i] = entry;
        self.len += 1;
    }

    fn remove_at(&mut self, i: usize) -> (K, u64) {
        debug_assert!(i < self.len);
        let old = self.entries[i];
        self.entries.copy_within(i + 1..self.len, i);
        self.len -= 1;
        old
    }
}

/// At least two children per branch bound the ancestor count by the number
/// of bits in a pool index. Only mutations need this temporary path.
struct Path {
    parents: [(usize, usize); usize::BITS as usize],
    depth: usize,
}

impl Path {
    fn new() -> Self {
        Self {
            parents: [(0, 0); usize::BITS as usize],
            depth: 0,
        }
    }

    fn push(&mut self, parent: usize, slot: usize) {
        self.parents[self.depth] = (parent, slot);
        self.depth += 1;
    }

    fn upwards(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.parents[..self.depth].iter().rev().copied()
    }
}

/// Ordered map from unique keys to 64-bit payloads with bounded page storage.
/// K must have a stable total order. Use composite keys for non-unique fields.
pub struct BPlusTree<'a, K = u64, const N: usize = DEFAULT_FANOUT> {
    pages: &'a mut [TreePage<K, N>],
    root: usize,
    free_head: usize,
    free_count: usize,
    len: usize,
}

impl<'a, K: Ord + Copy, const N: usize> BPlusTree<'a, K, N> {
    /// Initialize an empty index, discarding previous scratch contents.
    /// The first page becomes an empty root leaf.
    pub fn new(pages: &'a mut [TreePage<K, N>]) -> Result<Self, TreeError> {
        if N < 4 || !N.is_multiple_of(2) {
            return Err(TreeError::InvalidFanout);
        }
        if pages.is_empty() {
            return Err(TreeError::OutOfPages);
        }
        let mut tree = Self {
            pages,
            root: 0,
            free_head: END,
            free_count: 0,
            len: 0,
        };
        for id in (0..tree.pages.len()).rev() {
            tree.recycle(id);
        }
        tree.root = tree.acquire(Kind::Leaf);
        Ok(tree)
    }

    // The filesystem keeps two equal-sized banks. Copy page links as well
    // as records so a draft needs no additional splits or page capacity.
    pub(crate) fn copy_from(&mut self, source: &Self) {
        self.pages.copy_from_slice(source.pages);
        self.root = source.root;
        self.free_head = source.free_head;
        self.free_count = source.free_count;
        self.len = source.len;
    }

    // Recovery inserts sorted keys. Each split leaves N/2 entries behind
    // and only the rightmost page continues growing. A live tree after
    // deletion and merging can be denser than this reconstruction.
    pub(crate) fn check_sorted_rebuild(&self, mut keys: usize) -> Result<(), TreeError> {
        let mut pages = self.pages.len();
        while keys > N {
            let level = 1 + (keys - N).div_ceil(N / 2);
            if level >= pages {
                return Err(TreeError::OutOfPages); // still need a parent
            }
            pages -= level;
            keys = level;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Pages in use, including the root even when the tree is empty.
    pub fn pages_used(&self) -> usize {
        self.pages.len() - self.free_count
    }

    fn recycle(&mut self, id: usize) {
        let page = &mut self.pages[id];
        page.kind = Kind::Free;
        page.len = 0;
        page.next = self.free_head;
        self.free_head = id;
        self.free_count += 1;
    }

    // Only called at initialization or after split preflight.
    fn acquire(&mut self, kind: Kind) -> usize {
        let id = self.free_head;
        let page = &mut self.pages[id];
        debug_assert_eq!(page.kind, Kind::Free);
        self.free_head = page.next;
        self.free_count -= 1;
        page.next = END;
        page.kind = kind;
        id
    }

    fn link(&self, child: usize) -> (K, u64) {
        let page = &self.pages[child];
        debug_assert!(page.len > 0);
        (page.entries[0].0, child as u64)
    }

    fn descend(&self, key: K, mut visit: impl FnMut(usize, usize)) -> usize {
        let mut id = self.root;
        while self.pages[id].kind == Kind::Branch {
            let page = &self.pages[id];
            // A new global minimum goes down the leftmost path.
            let i = page.upper(key).saturating_sub(1);
            visit(id, i);
            id = page.child(i);
        }
        id
    }

    pub fn get(&self, key: K) -> Option<u64> {
        let leaf = &self.pages[self.descend(key, |_, _| {})];
        let &(k, v) = leaf.items().get(leaf.lower(key))?;
        (k == key).then_some(v)
    }

    /// Greatest key no larger than the query, useful for extent lookup.
    pub fn floor(&self, key: K) -> Option<(K, u64)> {
        let leaf = &self.pages[self.descend(key, |_, _| {})];
        let i = leaf.upper(key).checked_sub(1)?;
        Some(leaf.entries[i])
    }

    /// Least key no smaller than the query, possibly in the next leaf.
    pub fn lower_bound(&self, key: K) -> Option<(K, u64)> {
        self.range(key..).next()
    }

    /// Seek once, then follow leaf links. Inverted ranges yield no entries.
    pub fn range(&self, bounds: impl RangeBounds<K>) -> impl Iterator<Item = (K, u64)> + '_ {
        let (mut id, mut i) = match bounds.start_bound() {
            Bound::Unbounded => {
                let mut first = self.root;
                while self.pages[first].kind == Kind::Branch {
                    first = self.pages[first].child(0);
                }
                (first, 0)
            }
            Bound::Included(&k) => {
                let first = self.descend(k, |_, _| {});
                (first, self.pages[first].lower(k))
            }
            Bound::Excluded(&k) => {
                let first = self.descend(k, |_, _| {});
                (first, self.pages[first].upper(k))
            }
        };
        let end = bounds.end_bound().cloned();
        core::iter::from_fn(move || {
            while id != END {
                let page = &self.pages[id];
                if i == page.len {
                    id = page.next;
                    i = 0;
                    continue;
                }
                let entry = page.entries[i];
                let in_range = match end {
                    Bound::Unbounded => true,
                    Bound::Included(k) => entry.0 <= k,
                    Bound::Excluded(k) => entry.0 < k,
                };
                if !in_range {
                    id = END;
                    return None;
                }
                i += 1;
                return Some(entry);
            }
            None
        })
    }

    /// Insert or replace. Updating an existing key never allocates. If an
    /// insertion would exhaust the pool, no entry, link or counter changes.
    pub fn insert(&mut self, key: K, value: u64) -> Result<Option<u64>, TreeError> {
        let mut path = Path::new();
        let leaf = self.descend(key, |p, i| path.push(p, i));
        let page = &self.pages[leaf];
        let pos = page.lower(key);
        if pos < page.len && page.entries[pos].0 == key {
            return Ok(Some(core::mem::replace(
                &mut self.pages[leaf].entries[pos].1,
                value,
            )));
        }

        // One sibling for each consecutive full page from the leaf up.
        // Splitting the root also requires a new parent.
        if page.len == N {
            let parents = path
                .upwards()
                .take_while(|&(p, _)| self.pages[p].len == N)
                .count();
            let needed = 1 + parents + usize::from(parents == path.depth);
            if needed > self.free_count {
                return Err(TreeError::OutOfPages);
            }
        }

        let mut child = leaf;
        let mut sibling = self.add_entry(leaf, pos, (key, value));
        for (parent, slot) in path.upwards() {
            let link = self.link(child);
            if sibling.is_none() && self.pages[parent].entries[slot].0 == link.0 {
                break;
            }
            self.pages[parent].entries[slot] = link;
            sibling = sibling.and_then(|right| self.add_entry(parent, slot + 1, self.link(right)));
            child = parent;
        }
        if let Some(right) = sibling {
            let root = self.acquire(Kind::Branch);
            let left_link = self.link(self.root);
            let right_link = self.link(right);
            self.pages[root].insert_at(0, left_link);
            self.pages[root].insert_at(1, right_link);
            self.root = root;
        }
        self.len += 1;
        Ok(None)
    }

    // Split before inserting so that the extra entry needs no temporary page.
    fn add_entry(&mut self, id: usize, pos: usize, entry: (K, u64)) -> Option<usize> {
        if self.pages[id].len < N {
            self.pages[id].insert_at(pos, entry);
            return None;
        }
        let right = self.acquire(self.pages[id].kind);
        let [a, b] = self
            .pages
            .get_disjoint_mut([id, right])
            .expect("fresh sibling");
        let mid = N / 2;
        b.entries[..mid].copy_from_slice(&a.entries[mid..]);
        a.len = mid;
        b.len = mid;
        if a.kind == Kind::Leaf {
            b.next = a.next;
            a.next = right;
        }
        if pos < mid {
            a.insert_at(pos, entry);
        } else {
            b.insert_at(pos - mid, entry);
        }
        Some(right)
    }

    /// Delete one key and return its former value. Removal only releases
    /// pages, so it also works with a full pool.
    pub fn remove(&mut self, key: K) -> Option<u64> {
        let mut path = Path::new();
        let mut child = self.descend(key, |p, i| path.push(p, i));
        let pos = self.pages[child].lower(key);
        if self.pages[child].items().get(pos)?.0 != key {
            return None;
        }
        let (_, value) = self.pages[child].remove_at(pos);
        self.len -= 1;
        for (parent, slot) in path.upwards() {
            // Every non-root page had at least N/2 >= 2 entries. Its
            // minimum still exists even if it now needs rebalancing.
            let link = self.link(child);
            let underfull = self.pages[child].len < N / 2;
            if !underfull && self.pages[parent].entries[slot].0 == link.0 {
                break;
            }
            self.pages[parent].entries[slot] = link;
            if underfull {
                self.rebalance(parent, slot);
            }
            child = parent;
        }
        let root = &self.pages[self.root];
        if root.kind == Kind::Branch && root.len == 1 {
            let old = self.root;
            self.root = root.child(0);
            self.recycle(old);
        }
        Some(value)
    }

    // Select an adjacent pair within the same parent. Exactly one page is
    // short by one entry. Moving branch entries also moves their child links.
    fn rebalance(&mut self, parent: usize, slot: usize) {
        let i = slot.saturating_sub(1);
        let left = self.pages[parent].child(i);
        let right = self.pages[parent].child(i + 1);
        let [a, b] = self
            .pages
            .get_disjoint_mut([left, right])
            .expect("distinct children");
        debug_assert_eq!(a.kind, b.kind);
        if a.len + b.len < N {
            // The sibling is at minimum occupancy. Keep the left page.
            a.entries[a.len..a.len + b.len].copy_from_slice(b.items());
            a.len += b.len;
            a.next = b.next;
            self.pages[parent].remove_at(i + 1);
            self.recycle(right);
        } else {
            if a.len < N / 2 {
                a.insert_at(a.len, b.remove_at(0));
            } else {
                b.insert_at(0, a.remove_at(a.len - 1));
            }
            // The left minimum stays fixed. The right minimum always changes.
            self.pages[parent].entries[i + 1] = self.link(right);
        }
    }
}
