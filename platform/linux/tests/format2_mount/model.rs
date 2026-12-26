// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A model of a directory tree, and random operations that run on it and on the
//! mount. Each of them is one request, so each is one step: a crash leaves the
//! state before it or after it.

use crate::Rng;
use nix::{
    errno::Errno,
    fcntl::{AT_FDCWD, FallocateFlags, RenameFlags, fallocate, renameat2},
};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{DirEntryExt, FileExt, MetadataExt, symlink},
    path::Path,
    sync::Arc,
};

pub const PAGE: usize = 4096;
/// The largest file of a session.
const SIZE: usize = 40 * PAGE;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Dir,
    Link(String),
    /// Number of the content, shared by all names.
    File(u64),
}

/// The state. A copy is cheap: contents are shared until they change.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Tree {
    /// By path below the root of the session, `a/b`.
    pub names: BTreeMap<String, Node>,
    pub files: BTreeMap<u64, Arc<Vec<u8>>>,
    next: u64,
}

/// What `stat`, `readlink` and `read` show of one name.
#[derive(Clone, PartialEq, Eq)]
pub enum Seen {
    Dir(u64),
    Link(String),
    File(u64, Arc<Vec<u8>>),
}

impl std::fmt::Debug for Seen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dir(links) => write!(f, "directory, {links} links"),
            Self::Link(target) => write!(f, "link of {} bytes", target.len()),
            Self::File(links, bytes) => {
                let sum = bytes.iter().fold(7u64, |s, b| {
                    s.wrapping_mul(0x100_0000_01b3).wrapping_add(u64::from(*b))
                });
                write!(f, "{} bytes, {links} links, sum {sum:x}", bytes.len())
            }
        }
    }
}

impl Tree {
    fn links(&self, number: u64) -> u64 {
        let same = |n: &&Node| **n == Node::File(number);
        self.names.values().filter(same).count() as u64
    }

    fn children<'a>(&'a self, dir: &'a str) -> impl Iterator<Item = (&'a String, &'a Node)> {
        self.names
            .iter()
            .filter(move |(path, _)| parent(path) == dir)
    }

    pub fn seen(&self) -> BTreeMap<String, Seen> {
        let show = |(path, node): (&String, &Node)| {
            let seen = match node {
                Node::Dir => {
                    let below = self.children(path).filter(|(_, n)| **n == Node::Dir);
                    Seen::Dir(2 + below.count() as u64)
                }
                Node::Link(target) => Seen::Link(target.clone()),
                Node::File(n) => Seen::File(self.links(*n), self.files[n].clone()),
            };
            (path.clone(), seen)
        };
        self.names.iter().map(show).collect()
    }

    /// Contents without a name and without a handle are gone.
    fn drop_unused(&mut self, handles: &[Handle]) {
        let used: Vec<_> = self
            .files
            .keys()
            .copied()
            .filter(|n| self.links(*n) != 0 || handles.iter().any(|h| h.number == *n))
            .collect();
        self.files.retain(|n, _| used.contains(n));
    }
}

fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |at| &path[..at])
}

/// Read the tree below `root` through the file system.
pub fn walk(root: &Path) -> BTreeMap<String, Seen> {
    fn visit(root: &Path, below: &str, out: &mut BTreeMap<String, Seen>) {
        for entry in fs::read_dir(root.join(below)).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let path = if below.is_empty() {
                name
            } else {
                format!("{below}/{name}")
            };
            let full = root.join(&path);
            let meta = full.symlink_metadata().unwrap();
            assert_eq!(meta.file_type(), entry.file_type().unwrap());
            assert_eq!(meta.ino(), entry.ino());
            let seen = if meta.is_dir() {
                visit(root, &path, out);
                Seen::Dir(meta.nlink())
            } else if meta.is_symlink() {
                let target = fs::read_link(&full).unwrap();
                Seen::Link(target.into_os_string().into_string().unwrap())
            } else {
                let bytes = fs::read(&full).unwrap();
                assert_eq!(bytes.len() as u64, meta.len(), "{path}");
                Seen::File(meta.nlink(), Arc::new(bytes))
            };
            assert!(out.insert(path, seen).is_none(), "listed twice");
        }
    }
    let mut out = BTreeMap::new();
    visit(root, "", &mut out);
    out
}

/// The first difference, short enough for a message.
pub fn difference(a: &BTreeMap<String, Seen>, b: &BTreeMap<String, Seen>) -> Option<String> {
    let mut paths: Vec<_> = a.keys().chain(b.keys()).collect();
    paths.sort_unstable();
    let path = paths.into_iter().find(|p| a.get(*p) != b.get(*p))?;
    Some(format!("{path}: {:?} and {:?}", a.get(path), b.get(path)))
}

/// An open file that stays open across renames and unlinks.
pub struct Handle {
    pub file: File,
    number: u64,
}

pub struct Session<'r> {
    pub root: &'r Path,
    pub tree: Tree,
    pub handles: Vec<Handle>,
    pub rng: Rng,
    /// The states that the last step could reach before it was acknowledged. Most are
    /// one request. A write that begins inside a page can be two, and each request can
    /// be a few transactions, so a crash can leave a prefix of whole pages.
    pub maybe: Vec<Tree>,
}

/// The outcome of a step: done, refused as expected, or an error that no rule
/// explains.
pub type Outcome = Result<(), io::Error>;

impl<'r> Session<'r> {
    pub fn new(root: &'r Path, seed: u64) -> Self {
        Self {
            root,
            tree: Tree::default(),
            handles: Vec::new(),
            rng: Rng::new(seed),
            maybe: Vec::new(),
        }
    }

    fn pick(&mut self, want: impl Fn(&Node) -> bool) -> Option<String> {
        let all: Vec<_> = self.tree.names.iter().filter(|(_, n)| want(n)).collect();
        if all.is_empty() {
            return None;
        }
        let at = self.rng.below(all.len());
        Some(all[at].0.clone())
    }

    /// A path in a random directory. Few names, so that they collide often.
    fn place(&mut self) -> String {
        let dir = if self.rng.below(3) == 0 {
            String::new()
        } else {
            self.pick(|n| *n == Node::Dir).unwrap_or_default()
        };
        let long = self.rng.below(12) == 0;
        let name = format!(
            "n{}{}",
            self.rng.below(14),
            if long { "x".repeat(200) } else { String::new() }
        );
        if dir.is_empty() || dir.matches('/').count() > 2 {
            name
        } else {
            format!("{dir}/{name}")
        }
    }

    /// Hold the outcome of the system against that of the model. Changes the model
    /// only after the system has done it.
    fn settle(
        &mut self,
        what: &str,
        got: io::Result<()>,
        want: Result<(), Errno>,
        apply: impl FnOnce(&mut Tree),
    ) -> Outcome {
        match (got, want) {
            (Ok(()), Ok(())) => {
                apply(&mut self.tree);
                self.tree.drop_unused(&self.handles);
                self.maybe.push(self.tree.clone());
                Ok(())
            }
            (Err(got), Err(want)) if got.raw_os_error() == Some(want as i32) => Ok(()),
            (Err(got), Ok(())) => {
                let mut tree = self.tree.clone();
                apply(&mut tree);
                self.maybe.push(tree);
                Err(got)
            }
            // The server is gone.
            (Err(got), Err(_)) if matches!(got.raw_os_error(), Some(103 | 107)) => Err(got),
            (got, want) => panic!("{what}: {got:?}, expected {want:?}"),
        }
    }

    /// The state after the next operation, if it is done, and its outcome.
    pub fn step(&mut self) -> Outcome {
        self.maybe.clear();
        let choice = self.rng.below(100);
        match choice {
            0..=11 => self.create(),
            12..=39 => self.write(),
            40..=45 => self.truncate(),
            46..=50 => self.punch(),
            51..=57 => self.mkdir(),
            58..=62 => self.symlink(),
            63..=68 => self.link(),
            69..=80 => self.rename(),
            81..=89 => self.unlink(),
            90..=92 => self.rmdir(),
            93..=95 => self.open(),
            _ => self.close(),
        }
    }

    fn create(&mut self) -> Outcome {
        let path = self.place();
        let full = self.root.join(&path);
        let got = OpenOptions::new().write(true).create_new(true).open(full);
        let want = match self.tree.names.get(&path) {
            Some(_) => Err(Errno::EEXIST),
            None => Ok(()),
        };
        self.settle("create", got.map(drop), want, |tree| {
            tree.next += 1;
            tree.files.insert(tree.next, Arc::default());
            tree.names.insert(path, Node::File(tree.next));
        })
    }

    /// Any file by name or by handle.
    fn target(&mut self) -> Option<(u64, File)> {
        if !self.handles.is_empty() && self.rng.below(3) == 0 {
            let at = self.rng.below(self.handles.len());
            let handle = &self.handles[at];
            return Some((handle.number, handle.file.try_clone().unwrap()));
        }
        let path = self.pick(|n| matches!(n, Node::File(_)))?;
        let Node::File(number) = self.tree.names[&path] else {
            return None;
        };
        // A dead server gives an error here, and the caller sees it at its next call.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.root.join(path));
        Some((number, file.ok()?))
    }

    fn write(&mut self) -> Outcome {
        let Some((number, file)) = self.target() else {
            return self.create();
        };
        let mut start = self.rng.below(SIZE);
        let mut length = 1 + self.rng.below(12 * PAGE);
        if self.rng.below(2) == 0 {
            start -= start % PAGE;
            length = length.next_multiple_of(PAGE);
        }
        let bytes = self.rng.bytes(length);
        let put = |tree: &mut Tree, end: usize| {
            let content = Arc::make_mut(tree.files.get_mut(&number).unwrap());
            if content.len() < end {
                content.resize(end, 0);
            }
            content[start..end].copy_from_slice(&bytes[..end - start]);
        };
        let end = start + length;
        for part in (start / PAGE + 1..=(end - 1) / PAGE).map(|p| p * PAGE) {
            let mut tree = self.tree.clone();
            put(&mut tree, part);
            self.maybe.push(tree);
        }
        // Only a crash makes it short.
        let got = file.write_all_at(&bytes, start as u64);
        self.settle("write", got, Ok(()), |tree| put(tree, end))
    }

    fn truncate(&mut self) -> Outcome {
        let Some((number, file)) = self.target() else {
            return self.create();
        };
        let size = self.rng.below(SIZE);
        let got = file.set_len(size as u64);
        self.settle("truncate", got, Ok(()), |tree| {
            Arc::make_mut(tree.files.get_mut(&number).unwrap()).resize(size, 0);
        })
    }

    fn punch(&mut self) -> Outcome {
        let Some((number, file)) = self.target() else {
            return self.create();
        };
        let start = self.rng.below(SIZE);
        let length = 1 + self.rng.below(10 * PAGE);
        let mode = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        let got = fallocate(&file, mode, start as i64, length as i64);
        self.settle("punch", got.map_err(Into::into), Ok(()), |tree| {
            let content = Arc::make_mut(tree.files.get_mut(&number).unwrap());
            let end = content.len();
            content[start.min(end)..(start + length).min(end)].fill(0);
        })
    }

    fn mkdir(&mut self) -> Outcome {
        let path = self.place();
        let got = fs::create_dir(self.root.join(&path));
        let want = match self.tree.names.get(&path) {
            Some(_) => Err(Errno::EEXIST),
            None => Ok(()),
        };
        self.settle("mkdir", got, want, |tree| {
            tree.names.insert(path, Node::Dir);
        })
    }

    fn symlink(&mut self) -> Outcome {
        let path = self.place();
        let length = [1, 40, 112, 113, 600, 4095][self.rng.below(6)];
        let target = format!("{:/<1$}", self.rng.below(9), length);
        let got = symlink(&target, self.root.join(&path));
        let want = match self.tree.names.get(&path) {
            Some(_) => Err(Errno::EEXIST),
            None => Ok(()),
        };
        self.settle("symlink", got, want, |tree| {
            tree.names.insert(path, Node::Link(target));
        })
    }

    fn link(&mut self) -> Outcome {
        let Some(old) = self.pick(|n| matches!(n, Node::File(_))) else {
            return self.create();
        };
        let new = self.place();
        let got = fs::hard_link(self.root.join(&old), self.root.join(&new));
        let want = match self.tree.names.get(&new) {
            Some(_) => Err(Errno::EEXIST),
            None => Ok(()),
        };
        self.settle("link", got, want, |tree| {
            let node = tree.names[&old].clone();
            tree.names.insert(new, node);
        })
    }

    fn rename(&mut self) -> Outcome {
        let Some(old) = self.pick(|_| true) else {
            return self.create();
        };
        let new = self.place();
        let keep = self.rng.below(4) == 0;
        let (from, to) = (self.root.join(&old), self.root.join(&new));
        let got = if keep {
            renameat2(
                AT_FDCWD,
                &from,
                AT_FDCWD,
                &to,
                RenameFlags::RENAME_NOREPLACE,
            )
            .map_err(Into::into)
        } else {
            fs::rename(from, to)
        };
        let source = self.tree.names[&old].clone();
        let is_dir = source == Node::Dir;
        let below =
            |path: &str, dir: &str| path.starts_with(dir) && path[dir.len()..].starts_with('/');
        let full = |dir: &str| self.tree.children(dir).next().is_some();
        let want = match self.tree.names.get(&new) {
            Some(_) if keep => Err(Errno::EEXIST),
            _ if below(&new, &old) => Err(Errno::EINVAL),
            _ if below(&old, &new) => Err(Errno::ENOTEMPTY),
            _ if old == new => Ok(()),
            Some(Node::Dir) if !is_dir => Err(Errno::EISDIR),
            Some(Node::Dir) if full(&new) => Err(Errno::ENOTEMPTY),
            Some(Node::Link(_) | Node::File(_)) if is_dir => Err(Errno::ENOTDIR),
            _ => Ok(()),
        };
        self.settle("rename", got, want, |tree| {
            // Two names of one file both stay.
            if tree.names.get(&new) == Some(&source) && matches!(source, Node::File(_)) {
                return;
            }
            let moved: Vec<_> = tree
                .names
                .keys()
                .filter(|p| **p == old || below(p, &old))
                .cloned()
                .collect();
            for path in moved {
                let node = tree.names.remove(&path).unwrap();
                tree.names
                    .insert(format!("{new}{}", &path[old.len()..]), node);
            }
        })
    }

    fn unlink(&mut self) -> Outcome {
        let Some(path) = self.pick(|n| *n != Node::Dir) else {
            return self.create();
        };
        let got = fs::remove_file(self.root.join(&path));
        self.settle("unlink", got, Ok(()), |tree| {
            tree.names.remove(&path);
        })
    }

    fn rmdir(&mut self) -> Outcome {
        let Some(path) = self.pick(|n| *n == Node::Dir) else {
            return self.create();
        };
        let got = fs::remove_dir(self.root.join(&path));
        let want = match self.tree.children(&path).next() {
            Some(_) => Err(Errno::ENOTEMPTY),
            None => Ok(()),
        };
        self.settle("rmdir", got, want, |tree| {
            tree.names.remove(&path);
        })
    }

    fn open(&mut self) -> Outcome {
        if self.handles.len() < 12
            && let Some((number, file)) = self.target()
        {
            self.handles.push(Handle { file, number });
        }
        Ok(())
    }

    fn close(&mut self) -> Outcome {
        if !self.handles.is_empty() {
            let at = self.rng.below(self.handles.len());
            self.handles.swap_remove(at);
            self.tree.drop_unused(&self.handles);
        }
        Ok(())
    }

    /// Every open file shows the content of the model, whether it has a name or not.
    pub fn check_handles(&self) {
        for handle in &self.handles {
            let want = &self.tree.files[&handle.number];
            let meta = handle.file.metadata().unwrap();
            assert_eq!(meta.len(), want.len() as u64);
            assert_eq!(meta.nlink(), self.tree.links(handle.number));
            let mut got = vec![0; want.len() + 1];
            let mut done = 0;
            loop {
                let n = handle.file.read_at(&mut got[done..], done as u64).unwrap();
                if n == 0 {
                    break;
                }
                done += n;
            }
            assert!(got[..done] == want[..], "content of an open file");
        }
    }

    pub fn check(&self) {
        if let Some(text) = difference(&walk(self.root), &self.tree.seen()) {
            panic!("the mount and the model differ at {text}");
        }
        self.check_handles();
    }

    /// All handles go with the mount.
    pub fn close_all(&mut self) {
        self.handles.clear();
        self.tree.drop_unused(&[]);
    }
}
