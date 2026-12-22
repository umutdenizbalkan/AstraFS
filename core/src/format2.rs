// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! **Provisional** format 2: the codecs of META2a, the formatter and
//! journal engine of META2b, and the first part of META2c: a coherent view of
//! one group, traversal of its trees and transaction-local allocation.
//!
//! Everything here follows the format 2 design candidate in
//! `doc/format1.md`. The layout is not frozen and a later review may change
//! it. The codecs judge bytes that the caller supplies and touch no device.
//! [`mkfs`] and the [`journal`] engine write, and [`view`], [`tree`] and
//! [`alloc`] read, on a device that the caller names explicitly. A plan of the
//! allocator commits through the journal's writer. Nothing here changes the
//! shape of a tree, knows a name or mounts a volume. The legacy formats, their probe and every existing path
//! are unchanged.
//!
//! Each codec separates three kinds of check:
//!
//! - **local** checks need only the block: checksums, zero rules, key order,
//!   item bounds and field ranges;
//! - **context** checks need what the caller knows: the expected address,
//!   owner and generation, the group layout, the volume ID and the features.
//!   They take an explicit [`Context`] or expectation, never a default;
//! - **deferred** checks need other blocks, such as parent key ranges, tree
//!   reachability, link counts and ownership. No decoder reports them as
//!   verified. [`tree`] checks key ranges, owners and levels on the paths it
//!   visits. The rest is later META2c work.
//!
//! `doc/format2-codecs.md` maps each structure to its tests,
//! `doc/format2-journal.md` does the same for the formatter and the journal,
//! and `doc/format2-trees.md` for views, trees and allocation.

pub mod alloc;
pub mod anchor;
mod bytes;
pub mod dir;
pub mod envelope;
pub mod error;
pub mod free;
pub mod header;
pub mod inode;
pub mod journal;
pub mod layout;
pub mod mapping;
pub mod mkfs;
pub mod mutate;
pub mod names;
pub mod namespace;
pub mod node;
pub mod orphan;
pub mod siphash;
mod slotted;
pub mod tree;
pub mod view;
pub mod xxh64;

pub use envelope::Context;
pub use error::{Error, Field, Problem, Structure};
