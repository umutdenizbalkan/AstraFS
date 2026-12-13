// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Structural checks have access to private page links. The independent
//! map and heap-backed test pool are only used by the host test harness.
extern crate std;

use self::std::{collections::BTreeMap, vec, vec::Vec};
use super::*;

struct Audit {
    seen: Vec<bool>,
    previous_leaf: Option<usize>,
    previous_key: Option<u64>,
    records: usize,
}

impl Audit {
    fn visit<const N: usize>(&mut self, tree: &BPlusTree<'_, u64, N>, id: usize) -> usize {
        assert!(!self.seen[id], "cycle or shared page {id}");
        self.seen[id] = true;
        let page = &tree.pages[id];
        assert!(page.len <= N);
        if id != tree.root {
            assert!(page.len >= N / 2);
        }
        assert!(page.items().windows(2).all(|w| w[0].0 < w[1].0));

        match page.kind {
            Kind::Free => panic!("reachable free page"),
            Kind::Leaf => {
                if let Some(prev) = self.previous_leaf {
                    assert_eq!(tree.pages[prev].next, id);
                }
                self.previous_leaf = Some(id);
                for &(key, _) in page.items() {
                    assert!(self.previous_key.is_none_or(|k| k < key));
                    self.previous_key = Some(key);
                    self.records += 1;
                }
                1
            }
            Kind::Branch => {
                assert_eq!(page.next, END);
                assert!(page.len >= 2);
                let mut height = None;
                for (i, &(minimum, _)) in page.items().iter().enumerate() {
                    let child = page.child(i);
                    assert_eq!(minimum, tree.pages[child].items()[0].0);
                    let h = self.visit(tree, child);
                    assert_eq!(*height.get_or_insert(h), h, "unequal leaf depth");
                }
                height.unwrap() + 1
            }
        }
    }
}

fn audit<const N: usize>(tree: &BPlusTree<'_, u64, N>) -> usize {
    let mut check = Audit {
        seen: vec![false; tree.pages.len()],
        previous_leaf: None,
        previous_key: None,
        records: 0,
    };
    let height = check.visit(tree, tree.root);
    assert_eq!(tree.pages[check.previous_leaf.unwrap()].next, END);
    assert_eq!(check.records, tree.len());
    let mut next = tree.free_head;
    let mut free = 0;
    while next != END {
        assert!(!check.seen[next], "duplicate or live free-list member");
        check.seen[next] = true;
        let page = &tree.pages[next];
        assert_eq!(page.kind, Kind::Free);
        assert_eq!(page.len, 0);
        next = page.next;
        free += 1;
    }
    assert_eq!(free, tree.free_count);
    assert!(check.seen.iter().all(|&s| s), "orphaned page");
    height
}

#[test]
fn preflight_rejects_a_cascading_root_split_before_any_write() {
    // Four full child links. The rightmost leaf is also full. This next
    // insertion needs a leaf, a branch and a root, in that order.
    for capacity in 5..=8 {
        let mut pages = [TreePage::<u64, 4>::default(); 8];
        let mut tree = BPlusTree::new(&mut pages[..capacity]).unwrap();
        for key in 0..10 {
            assert_eq!(tree.insert(key, key), Ok(None));
        }
        assert_eq!(tree.pages_used(), 5);
        assert_eq!(audit(&tree), 2);
        let before = tree.pages.to_vec();
        let state = (tree.root, tree.free_head, tree.free_count, tree.len);
        if capacity < 8 {
            assert_eq!(tree.insert(10, 10), Err(TreeError::OutOfPages));
            assert_eq!(tree.pages, before.as_slice());
            assert_eq!(
                (tree.root, tree.free_head, tree.free_count, tree.len),
                state
            );
            assert_eq!(tree.insert(9, 55), Ok(Some(9)));
            assert_eq!(tree.remove(9), Some(55));
            assert_eq!(tree.insert(10, 10), Ok(None));
            assert_eq!(audit(&tree), 2);
        } else {
            assert_eq!(tree.insert(10, 10), Ok(None));
            assert_eq!(tree.pages_used(), 8);
            assert_eq!(audit(&tree), 3);
        }
    }
}

#[test]
fn borrow_from_each_side_then_merge_and_reuse_the_root() {
    let mut pages = [TreePage::<u64, 4>::default(); 3];
    let mut tree = BPlusTree::new(&mut pages).unwrap();
    for _ in 0..64 {
        for key in [2, 4, 6, 8, 10] {
            assert_eq!(tree.insert(key, key), Ok(None));
        }
        // [2,4] [6,8,10] -> [4,6] [8,10]
        assert_eq!(tree.remove(2), Some(2));
        assert_eq!(tree.pages[tree.root].entries[1].0, 8);
        assert_eq!(audit(&tree), 2);
        // [1,4,6] [8,10] -> [1,4] [6,8]
        assert_eq!(tree.insert(1, 1), Ok(None));
        assert_eq!(tree.remove(10), Some(10));
        assert_eq!(tree.pages[tree.root].entries[1].0, 6);
        assert_eq!(audit(&tree), 2);
        for key in [4, 8, 1, 6] {
            assert_eq!(tree.remove(key), Some(key));
            assert_eq!(audit(&tree), 1);
        }
        assert!(tree.is_empty());
        assert_eq!(tree.pages_used(), 1);
    }
}

fn compare<const N: usize>(capacity: usize, steps: usize, mut seed: u64) -> usize {
    let mut pages = vec![TreePage::<u64, N>::default(); capacity];
    let mut tree = BPlusTree::new(&mut pages).unwrap();
    let mut model = BTreeMap::new();
    let mut failures = 0;
    for step in 0..steps {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let key = (seed >> 16) % 512;
        if seed & 3 < 2 {
            match tree.insert(key, seed) {
                Ok(old) => assert_eq!(old, model.insert(key, seed)),
                Err(TreeError::OutOfPages) => {
                    assert!(!model.contains_key(&key));
                    failures += 1;
                }
                Err(other) => panic!("unexpected {other:?}"),
            }
        } else {
            assert_eq!(tree.remove(key), model.remove(&key));
        }
        assert_eq!(tree.len(), model.len());
        assert_eq!(tree.get(key), model.get(&key).copied());
        let query = (seed >> 32) % 514;
        assert_eq!(
            tree.floor(query),
            model.range(..=query).next_back().map(|(&k, &v)| (k, v))
        );
        assert_eq!(
            tree.lower_bound(query),
            model.range(query..).next().map(|(&k, &v)| (k, v))
        );
        if step % 31 == 0 || step + 1 == steps {
            audit(&tree);
            assert!(tree.range(..).eq(model.iter().map(|(&k, &v)| (k, v))));
            let window = key.min(query)..key.max(query);
            assert!(
                tree.range(window.clone())
                    .eq(model.range(window).map(|(&k, &v)| (k, v)))
            );
        }
    }
    for (k, v) in model {
        assert_eq!(tree.remove(k), Some(v));
        audit(&tree);
    }
    assert_eq!(tree.pages_used(), 1);
    failures
}

#[test]
fn ordered_map_oracle_checks_mixed_operations_and_pool_pressure() {
    assert_eq!(compare::<4>(512, 20_000, 0x41535452414653), 0);
    assert_eq!(compare::<16>(128, 20_000, 0xabcdef123456), 0);
    assert!(compare::<4>(19, 10_000, 0xa11c0c) > 0);
}

#[test]
fn default_fanout_splits_internal_pages_and_collapses_after_deletion() {
    const KEYS: u64 = 65_536;
    let mut pages = vec![TreePage::<u64>::default(); 600];
    let mut tree = BPlusTree::new(&mut pages).unwrap();
    for key in 0..KEYS {
        assert_eq!(tree.insert(key, !key), Ok(None));
    }
    assert_eq!(audit(&tree), 3);
    assert!(tree.range(..).eq((0..KEYS).map(|i| (i, !i))));
    for key in (0..KEYS).rev() {
        assert_eq!(tree.remove(key), Some(!key));
        if key % 4096 == 0 {
            audit(&tree);
        }
    }
    assert_eq!(tree.pages_used(), 1);
    assert_eq!(audit(&tree), 1);
}
