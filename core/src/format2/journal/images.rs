// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The images of a transaction, where they lie, in the order of its descriptor.
//!
//! A caller of the writer gives a list, and its order stays. A plan keeps its images in
//! slots, in the order in which they were staged, and they go out in home order. Then one
//! byte for each image names its slot. No list of homes and pages is made.

use super::{descriptor::MAX_IMAGES, storage::Pages};
use crate::Block;

/// The writer asks for each page up to three times: to check it, to pin it and to write it.
/// It holds a shared reference to the store of the pages in all that time.
pub(crate) trait Images {
    fn len(&self) -> usize;
    /// The home of image `i` of the descriptor.
    fn home(&self, i: usize) -> Option<u64>;
    fn page(&self, i: usize) -> Option<&Block>;
    /// Whether one of them is for `home`.
    fn contains(&self, home: u64) -> bool;

    fn homes(&self) -> impl Iterator<Item = u64> {
        (0..self.len()).filter_map(|i| self.home(i))
    }
}

impl Images for &[(u64, &Block)] {
    fn len(&self) -> usize {
        <[_]>::len(self)
    }
    fn home(&self, i: usize) -> Option<u64> {
        self.get(i).map(|image| image.0)
    }
    fn page(&self, i: usize) -> Option<&Block> {
        self.get(i).map(|image| image.1)
    }
    fn contains(&self, home: u64) -> bool {
        self.iter().any(|image| image.0 == home)
    }
}

/// The images of a plan. `homes` and `pages` go by slot, and `order` has the slots.
pub(crate) struct Planned<'a, P: Pages + ?Sized> {
    pub homes: &'a [u64],
    pub order: &'a [u8],
    pub pages: &'a P,
}

impl<P: Pages + ?Sized> Images for Planned<'_, P> {
    fn len(&self) -> usize {
        self.order.len()
    }
    fn home(&self, i: usize) -> Option<u64> {
        self.homes.get(usize::from(*self.order.get(i)?)).copied()
    }
    fn page(&self, i: usize) -> Option<&Block> {
        self.pages.page(usize::from(*self.order.get(i)?))
    }
    fn contains(&self, home: u64) -> bool {
        self.homes.contains(&home)
    }
}

/// Every slot fits into one byte.
const _: () = assert!(MAX_IMAGES <= 1 << u8::BITS);

/// The slots of `homes` by ascending home, in the first bytes of `out`. What was there does
/// not matter. `None` for more homes than one transaction has, or than `out` has room for.
#[inline(never)]
pub(crate) fn by_home<'o>(homes: &[u64], out: &'o mut [u8]) -> Option<&'o [u8]> {
    if homes.len() > MAX_IMAGES {
        return None;
    }
    let order = out.get_mut(..homes.len())?;
    for (slot, i) in order.iter_mut().zip(0..=u8::MAX) {
        *slot = i;
    }
    // Equal homes would go by slot. A plan has none, and the descriptor refuses them.
    let key = |slot: u8| (homes.get(usize::from(slot)), slot);
    heapsort(order, |a, b| key(a) < key(b));
    Some(order)
}

/// Heapsort: no recursion, no memory of its own, and at most `2 * n * (log2(n) + 1)`
/// comparisons in any order of the input.
fn heapsort(list: &mut [u8], mut less: impl FnMut(u8, u8) -> bool) {
    for root in (0..list.len() / 2).rev() {
        sift(list, root, &mut less);
    }
    for end in (1..list.len()).rev() {
        list.swap(0, end);
        sift(&mut list[..end], 0, &mut less);
    }
}

/// Move the entry at `root` down until none below it is larger.
fn sift(heap: &mut [u8], mut root: usize, less: &mut impl FnMut(u8, u8) -> bool) {
    loop {
        let mut child = 2 * root + 1;
        if child + 1 < heap.len() && less(heap[child], heap[child + 1]) {
            child += 1;
        }
        if child >= heap.len() || !less(heap[root], heap[child]) {
            return;
        }
        heap.swap(root, child);
        root = child;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::{println, vec, vec::Vec};

    /// The rank of each home by counting the smaller ones. It sorts nothing.
    fn reference(homes: &[u64]) -> Vec<u8> {
        let mut order = vec![0; homes.len()];
        for (slot, home) in homes.iter().enumerate() {
            let before = |(i, h): (usize, &u64)| (h, i) < (home, slot);
            let rank = homes.iter().enumerate().filter(|x| before(*x)).count();
            order[rank] = slot as u8;
        }
        order
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// Ascending homes: close together, far apart, or different in the high bits alone.
    fn ascending(n: usize, kind: usize) -> Vec<u64> {
        let home = |i: u64| match kind {
            0 => 700 + i,
            1 => i * (u64::MAX / 256) + 5,
            2 => i << 56 | 9,
            // The two halves of the address disagree.
            _ => i << 32 | (!i & 0xffff_ffff),
        };
        (0..n as u64).map(home).collect()
    }

    /// Every count that a transaction can have, in many orders.
    #[test]
    fn the_exact_permutation_for_every_count() {
        let mut rng = Rng(0x4b43_4f52_4531);
        let (mut cases, mut most) = (0, (0, 0));
        for n in 1..=MAX_IMAGES {
            for kind in 0..4 {
                let up = ascending(n, kind);
                assert!(up.is_sorted_by(|a, b| a < b));
                let mut lists = vec![up.clone(), up.iter().rev().copied().collect()];
                let mut nearly = up.clone();
                nearly.rotate_right(1);
                if n > 6 {
                    nearly.swap(3, 5);
                }
                lists.push(nearly);
                let ends = |i: usize| {
                    up[if i.is_multiple_of(2) {
                        i / 2
                    } else {
                        n - 1 - i / 2
                    }]
                };
                lists.push((0..n).map(ends).collect());
                for _ in 0..3 {
                    let mut list = up.clone();
                    for i in (1..n).rev() {
                        list.swap(i, (rng.next() % (i as u64 + 1)) as usize);
                    }
                    lists.push(list);
                }
                for homes in lists {
                    // Bytes from before, also behind the end.
                    let mut out = [rng.next() as u8 | 1; 4096];
                    let old = out[0];
                    let order = by_home(&homes, &mut out).unwrap().to_vec();
                    assert_eq!(order, reference(&homes), "{homes:?}");
                    let sorted: Vec<_> = order.iter().map(|s| homes[usize::from(*s)]).collect();
                    assert_eq!(sorted, up);
                    assert!(out[n..].iter().all(|b| *b == old), "only {n} bytes");

                    let mut count = 0;
                    let mut list: Vec<u8> = (0..n).map(|i| i as u8).collect();
                    heapsort(&mut list, |a, b| {
                        count += 1;
                        homes[usize::from(a)] < homes[usize::from(b)]
                    });
                    assert_eq!(list, order);
                    assert!(count <= 2 * n * (n.ilog2() as usize + 1), "{count} for {n}");
                    most = most.max((n, count));
                    cases += 1;
                }
            }
        }
        println!(
            "ORDER,cases={cases},comparisons for {} images: {}",
            most.0, most.1
        );
        assert_eq!(cases, 250 * 4 * 7);
    }

    #[test]
    fn the_limits_of_the_list() {
        let homes: Vec<u64> = (0..=MAX_IMAGES as u64).rev().collect();
        let mut out = [0xee; 4096];
        assert_eq!(by_home(&[], &mut out), Some(&[][..]));
        assert_eq!(by_home(&homes, &mut out), None);
        assert_eq!(by_home(&homes[1..], &mut out[..MAX_IMAGES - 1]), None);
        assert_eq!(out, [0xee; 4096], "a refusal changes nothing");
        let order = by_home(&homes[1..], &mut out[..MAX_IMAGES]).unwrap();
        assert!(order.iter().rev().copied().eq(0..MAX_IMAGES as u8));
        // Equal homes keep the order of their slots.
        let twice = [7, 3, 7, 3, 3, 7];
        assert_eq!(by_home(&twice, &mut out).unwrap(), [1, 3, 4, 0, 2, 5]);
    }

    /// Home, slot and page stay together.
    #[test]
    fn a_planned_view_follows_its_slots() {
        let pages: Vec<Block> = (0..5).map(|i| [i; 4096]).collect();
        let homes = [90, 10, 50, 30, 70];
        let mut out = [0xff; 5];
        let view = Planned {
            homes: &homes,
            order: by_home(&homes, &mut out).unwrap(),
            pages: &pages[..],
        };
        assert_eq!(view.len(), 5);
        assert!(view.homes().eq([10, 30, 50, 70, 90]));
        let slots: Vec<_> = (0..5).map(|i| view.page(i).unwrap()[0]).collect();
        assert_eq!(slots, [1, 3, 2, 4, 0]);
        assert!(view.contains(50) && !view.contains(51));
        assert_eq!((view.home(5), view.page(5)), (None, None));
    }
}
