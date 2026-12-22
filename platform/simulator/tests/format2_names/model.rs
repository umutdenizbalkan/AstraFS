// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A reference model: ordered maps of inodes and names with their relations.
//! It knows nothing of blocks, trees or keys beyond the hash of a name.

use crate::world::{Done, Op, State, at, attributes};
use astrafs_core::format2::{dir::entry_key, names::NameError};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub dir: bool,
    pub links: u32,
    pub parent: u64,
    pub generation: u64,
    pub change: u64,
    /// Seconds of the last change of the contents, of any change, and of the
    /// creation.
    pub times: [i64; 3],
}

/// The errors that names and inodes alone decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    Exists,
    NotDirectory,
    IsDirectory,
    NotEmpty,
    Cycle,
}

pub fn refusal<E: core::fmt::Debug>(error: &NameError<E>) -> Refusal {
    match error {
        NameError::NotFound => Refusal::NotFound,
        NameError::Exists => Refusal::Exists,
        NameError::NotDirectory => Refusal::NotDirectory,
        NameError::IsDirectory => Refusal::IsDirectory,
        NameError::NotEmpty => Refusal::NotEmpty,
        NameError::Cycle => Refusal::Cycle,
        other => panic!("unexpected {other:?}"),
    }
}

#[derive(Clone, Debug)]
pub struct Model {
    pub inodes: BTreeMap<u64, Inode>,
    pub names: BTreeMap<(u64, Vec<u8>), u64>,
    pub next: u64,
}

impl Model {
    pub fn new() -> Self {
        let root = Inode {
            dir: true,
            links: 2,
            parent: 1,
            generation: 1,
            change: 1,
            times: [0; 3],
        };
        Self {
            inodes: [(1, root)].into(),
            names: BTreeMap::new(),
            next: 2,
        }
    }

    fn dir(&self, number: u64) -> Result<(), Refusal> {
        match self.inodes.get(&number) {
            None => Err(Refusal::NotFound),
            Some(i) if !i.dir => Err(Refusal::NotDirectory),
            Some(_) => Ok(()),
        }
    }

    fn get(&self, dir: u64, name: &[u8]) -> Option<u64> {
        self.names.get(&(dir, name.to_vec())).copied()
    }

    fn is_empty(&self, dir: u64) -> bool {
        self.names
            .range((dir, Vec::new())..)
            .next()
            .is_none_or(|((d, _), _)| *d != dir)
    }

    fn touch(&mut self, number: u64, now: i64, contents: bool) -> &mut Inode {
        let inode = self.inodes.get_mut(&number).unwrap();
        inode.change += 1;
        inode.times[1] = now;
        if contents {
            inode.times[0] = now;
        }
        inode
    }

    /// Take away the last or another name of an inode.
    fn drop_name(&mut self, number: u64, now: i64) {
        let inode = &self.inodes[&number];
        if inode.dir || inode.links == 1 {
            self.inodes.remove(&number);
        } else {
            self.touch(number, now, false).links -= 1;
        }
    }

    pub fn apply(&mut self, op: &Op, now: i64, sequence: u64) -> Result<Done, Refusal> {
        match op {
            Op::Create(dir, name) | Op::Mkdir(dir, name) => {
                self.dir(*dir)?;
                if self.get(*dir, name).is_some() {
                    return Err(Refusal::Exists);
                }
                let is_dir = matches!(op, Op::Mkdir(..));
                let number = self.next;
                self.next += 1;
                let inode = Inode {
                    dir: is_dir,
                    links: if is_dir { 2 } else { 1 },
                    parent: if is_dir { *dir } else { 0 },
                    generation: sequence,
                    change: 1,
                    times: [now; 3],
                };
                self.inodes.insert(number, inode);
                self.names.insert((*dir, name.clone()), number);
                self.touch(*dir, now, true).links += u32::from(is_dir);
                Ok(Done::New(number))
            }
            Op::Link(file, dir, name) => {
                self.dir(*dir)?;
                if self.get(*dir, name).is_some() {
                    return Err(Refusal::Exists);
                }
                match self.inodes.get(file) {
                    None => return Err(Refusal::NotFound),
                    Some(i) if i.dir => return Err(Refusal::IsDirectory),
                    Some(_) => {}
                }
                self.names.insert((*dir, name.clone()), *file);
                self.touch(*file, now, false).links += 1;
                self.touch(*dir, now, true);
                Ok(Done::Changed)
            }
            Op::Unlink(dir, name) | Op::Rmdir(dir, name) => {
                self.dir(*dir)?;
                let number = self.get(*dir, name).ok_or(Refusal::NotFound)?;
                let is_dir = self.inodes[&number].dir;
                if matches!(op, Op::Rmdir(..)) != is_dir {
                    return Err(if is_dir {
                        Refusal::IsDirectory
                    } else {
                        Refusal::NotDirectory
                    });
                }
                if is_dir && !self.is_empty(number) {
                    return Err(Refusal::NotEmpty);
                }
                self.names.remove(&(*dir, name.clone()));
                self.touch(*dir, now, true).links -= u32::from(is_dir);
                self.drop_name(number, now);
                Ok(Done::Changed)
            }
            Op::Rename(from, old, to, new, replace) => {
                self.dir(*from)?;
                let number = self.get(*from, old).ok_or(Refusal::NotFound)?;
                self.dir(*to)?;
                let target = self.get(*to, new);
                if target.is_some() && !replace {
                    return Err(Refusal::Exists);
                }
                if target == Some(number) {
                    return Ok(Done::Unchanged);
                }
                let is_dir = self.inodes[&number].dir;
                let mut up = *to;
                while is_dir && up != 1 {
                    if up == number {
                        return Err(Refusal::Cycle);
                    }
                    up = self.inodes[&up].parent;
                }
                if let Some(target) = target {
                    match (is_dir, self.inodes[&target].dir) {
                        (true, false) => return Err(Refusal::NotDirectory),
                        (false, true) => return Err(Refusal::IsDirectory),
                        (true, true) if !self.is_empty(target) => return Err(Refusal::NotEmpty),
                        _ => {}
                    }
                }
                self.names.remove(&(*from, old.clone()));
                self.names.insert((*to, new.clone()), number);
                self.touch(*from, now, true).links -= u32::from(is_dir);
                if from == to {
                    self.inodes.get_mut(to).unwrap().links += u32::from(is_dir);
                } else {
                    self.touch(*to, now, true).links += u32::from(is_dir);
                }
                let moved = self.touch(number, now, false);
                if is_dir {
                    moved.parent = *to;
                }
                if let Some(target) = target {
                    self.inodes.get_mut(to).unwrap().links -= u32::from(is_dir);
                    self.drop_name(target, now);
                }
                Ok(Done::Changed)
            }
        }
    }

    /// Compare everything that a reader can see. [`State::read`] has checked
    /// the blocks behind it.
    pub fn check(&self, state: &State, hash_key: &[u8; 16]) {
        assert_eq!(state.next_inode, self.next);
        assert!(state.inodes.keys().eq(self.inodes.keys()));
        for (number, want) in &self.inodes {
            let r = &state.inodes[number];
            let got = Inode {
                dir: r.is_dir(),
                links: r.links,
                parent: r.parent,
                generation: r.generation,
                change: r.change,
                times: [r.times[1].0, r.times[2].0, r.times[3].0],
            };
            assert_eq!(got, *want, "inode {number}");
            if *number != 1 {
                let a = attributes(want.times[2]);
                let kind = if want.dir { 0o040_000 } else { 0o100_000 };
                assert_eq!((r.uid, r.gid), (a.uid, a.gid));
                assert_eq!(r.mode, kind | a.permissions);
                assert_eq!(r.times[0].1, at(0).nanoseconds);
                assert_eq!(r.times[0].0, want.times[2]);
            }
        }
        let mut names = 0;
        for (dir, entries) in &state.names {
            for (key, e) in entries {
                assert_eq!(self.get(*dir, &e.name), Some(e.inode));
                // No two names of these runs share a bucket.
                assert_eq!(entry_key(hash_key, &e.name, 0), Some(*key));
                names += 1;
            }
        }
        assert_eq!(names, self.names.len());
    }
}
