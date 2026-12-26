// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a user knows of a group: names, links, sizes, times, contents and uses. It
//! follows from the operations alone. No code of the core and nothing that the
//! core stored goes into it, except the places of new file blocks, which it learns
//! once and then holds the group to.

use crate::{
    kin,
    model::{BLOCK, FileOp, Model},
    world::{Done, Op, State, at, attributes},
};
use astrafs_core::format2::{dir::entry_key, reclaim::Reclaimed};
use std::collections::{BTreeMap, BTreeSet};

/// An inode without a name.
#[derive(Clone, Debug)]
pub struct Ghost {
    pub inode: kin::Inode,
    /// A step of its removal is done, so its contents are nobody's any more.
    pub dying: bool,
}

#[derive(Clone, Debug)]
pub struct Truth {
    pub names: kin::Model,
    pub files: BTreeMap<u64, Model>,
    /// Targets of symlinks. A long one is also a file.
    pub links: BTreeMap<u64, Vec<u8>>,
    pub ghosts: BTreeMap<u64, Ghost>,
    pub open: BTreeMap<u64, usize>,
    /// The last time stamp.
    pub clock: i64,
}

impl Truth {
    pub fn new() -> Self {
        Self {
            names: kin::Model::new(),
            files: BTreeMap::new(),
            links: BTreeMap::new(),
            ghosts: BTreeMap::new(),
            open: BTreeMap::new(),
            clock: 100,
        }
    }

    pub fn is_open(&self, number: u64) -> bool {
        self.open.contains_key(&number)
    }

    fn inode(&mut self, number: u64) -> &mut kin::Inode {
        match self.ghosts.get_mut(&number) {
            Some(ghost) => &mut ghost.inode,
            None => self.names.inodes.get_mut(&number).unwrap(),
        }
    }

    /// Links of an inode, 0 for one that is gone.
    pub fn links_of(&self, number: u64) -> u32 {
        self.names.inodes.get(&number).map_or(0, |i| i.links)
    }

    fn has_blocks(&self, number: u64) -> bool {
        self.files.get(&number).is_some_and(|f| !f.slots.is_empty())
    }

    /// An operation on names that the group has done. `stored` is the state before
    /// it: a pending truncate can hold blocks that the file has no more.
    pub fn name(&mut self, op: &Op, now: i64, sequence: u64, stored: &State) -> Done {
        let old = self.names.clone();
        let done = self
            .names
            .apply(op, now, sequence)
            .unwrap_or_else(|e| panic!("the model refuses {op:?}: {e:?}"));
        if let Done::New(number) = done
            && matches!(op, Op::Create(..))
        {
            self.files.insert(number, Model::default());
        }
        for (number, inode) in old.inodes {
            if self.names.inodes.contains_key(&number) {
                continue;
            }
            let waits = stored.orphans.contains_key(&number);
            if self.is_open(number) || self.has_blocks(number) || waits {
                let mut inode = inode;
                inode.links = 0;
                inode.change += 1;
                inode.times[1] = now;
                let dying = false;
                self.ghosts.insert(number, Ghost { inode, dying });
            } else {
                self.gone(number);
            }
        }
        done
    }

    /// A new symlink. A long target is a file of one block as well.
    pub fn symlink(&mut self, dir: u64, name: &[u8], target: &[u8], now: i64, plan: u64) -> Done {
        let op = Op::Create(dir, name.to_vec());
        let done = self.names.apply(&op, now, plan).unwrap();
        let Done::New(number) = done else {
            panic!("{done:?}")
        };
        self.links.insert(number, target.to_vec());
        if target.len() > 112 {
            let mut file = Model::default();
            file.apply(
                &FileOp::Write(0, target.to_vec()),
                target.len() as u64,
                plan,
            );
            self.files.insert(number, file);
        }
        done
    }

    fn gone(&mut self, number: u64) {
        self.ghosts.remove(&number);
        self.files.remove(&number);
        self.links.remove(&number);
    }

    /// A chunk of a file operation.
    pub fn file(&mut self, number: u64, op: &FileOp, done: u64, now: i64, sequence: u64) {
        let model = self.files.get_mut(&number).unwrap();
        let before = model.changes;
        model.apply(op, done, sequence);
        if model.changes != before {
            let inode = self.inode(number);
            inode.change += 1;
            inode.times[0] = now;
            inode.times[1] = now;
        }
    }

    /// A step of the worker.
    pub fn reclaimed(&mut self, done: &Reclaimed) {
        match done {
            Reclaimed::Idle | Reclaimed::Passed => {}
            Reclaimed::Part { inode, .. } | Reclaimed::Truncated { inode, .. } => {
                // The rest of a truncate changes nothing that anybody sees.
                if !self.is_open(*inode)
                    && let Some(ghost) = self.ghosts.get_mut(inode)
                {
                    ghost.dying = true;
                }
            }
            Reclaimed::Removed { inode, .. } => {
                assert!(self.ghosts.contains_key(inode) && !self.is_open(*inode));
                self.gone(*inode);
            }
        }
    }

    pub fn open(&mut self, number: u64) {
        *self.open.entry(number).or_insert(0) += 1;
    }

    pub fn close(&mut self, number: u64) {
        let n = self.open.get_mut(&number).unwrap();
        *n -= 1;
        if *n == 0 {
            self.open.remove(&number);
        }
    }

    /// All references end with the power.
    pub fn restart(&mut self) {
        self.open.clear();
    }

    /// The blocks of a file that `State::pending` does not count are its own.
    fn check_file(&mut self, number: u64, state: &State, before: &BTreeSet<u64>) {
        let (record, file) = (&state.inodes[&number], &state.files[&number]);
        let model = self.files.get_mut(&number).unwrap();
        match state.pending(number) {
            None => model.check(record, file, before),
            Some(cut) => {
                let mut file = file.clone();
                file.cells.split_off(&cut);
                model.check(record, &file, before);
            }
        }
    }

    /// Hold a stored state against everything here. `before` are the blocks that
    /// were in use before the last transaction.
    pub fn check(&mut self, state: &State, hash_key: &[u8; 16], before: &BTreeSet<u64>) {
        assert_eq!(state.next_inode, self.names.next);
        let mut known: BTreeSet<_> = self.names.inodes.keys().copied().collect();
        known.extend(self.ghosts.keys());
        assert_eq!(state.inodes.keys().copied().collect::<BTreeSet<_>>(), known);
        for number in known {
            let ghost = self.ghosts.get(&number).cloned();
            let want = match &ghost {
                Some(ghost) => &ghost.inode,
                None => &self.names.inodes[&number],
            };
            let r = &state.inodes[&number];
            let got = kin::Inode {
                dir: r.is_dir(),
                links: r.links,
                parent: r.parent,
                generation: r.generation,
                change: r.change,
                times: [r.times[1].0, r.times[2].0, r.times[3].0],
            };
            let mut want = want.clone();
            if want.dir && want.links == 0 {
                want.parent = got.parent;
            }
            assert_eq!(got, want, "inode {number}");
            if number != 1 {
                let a = attributes(want.times[2]);
                let kind = match (want.dir, self.links.contains_key(&number)) {
                    (true, _) => 0o040_000,
                    (_, true) => 0o120_000,
                    _ => 0o100_000,
                };
                assert_eq!((r.uid, r.gid), (a.uid, a.gid));
                assert_eq!(r.mode, kind | a.permissions);
                assert_eq!(r.times[0], (want.times[2], at(0).nanoseconds));
            }
            if ghost.as_ref().is_some_and(|g| g.dying) {
                continue;
            }
            if let Some(target) = self.links.get(&number)
                && !self.files.contains_key(&number)
            {
                assert_eq!((r.size, &r.target), (target.len() as u64, target));
            } else if self.files.contains_key(&number) {
                self.check_file(number, state, before);
            }
        }
        let mut names = 0;
        for (dir, entries) in &state.names {
            for (key, e) in entries {
                let known = self.names.names.get(&(*dir, e.name.clone()));
                assert_eq!(known, Some(&e.inode), "a name in {dir}");
                assert_eq!(entry_key(hash_key, &e.name, 0), Some(*key));
                names += 1;
            }
        }
        assert_eq!(names, self.names.names.len());
    }

    /// The regular files that an operation can use: with a name, or open.
    pub fn usable(&self) -> Vec<u64> {
        let named = |n: &u64| self.names.inodes.contains_key(n) || self.is_open(*n);
        let regular = |n: &u64| !self.links.contains_key(n);
        self.files
            .keys()
            .copied()
            .filter(|n| named(n) && regular(n))
            .collect()
    }

    pub fn directories(&self) -> Vec<u64> {
        let all = self.names.inodes.iter().filter(|(_, i)| i.dir);
        all.map(|(n, _)| *n).collect()
    }

    /// The bytes of a file that a read has to return.
    pub fn bytes(&self, number: u64, offset: u64) -> Vec<u8> {
        self.files[&number].bytes(offset, 8 * BLOCK as usize)
    }
}
