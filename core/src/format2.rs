// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! **Provisional** format 2 codecs (META2a).
//!
//! These encoders and decoders follow the format 2 design candidate in
//! `doc/format1.md`. The layout is not frozen and a later review may change
//! it. Nothing here mounts, replays, commits, checkpoints, walks a tree or
//! touches a device: every function judges bytes that the caller supplies.
//! The legacy formats, their probe and every existing path are unchanged.
//!
//! Each structure separates three kinds of check:
//!
//! - **local** checks need only the block: checksums, zero rules, key order,
//!   item bounds and field ranges;
//! - **context** checks need what the caller knows: the expected address,
//!   owner and generation, the group layout, the volume ID and the features.
//!   They take an explicit [`Context`] or expectation, never a default;
//! - **deferred** checks need other blocks, such as parent key ranges, tree
//!   reachability, link counts, summary rebuilds and ownership. META2b and
//!   META2c own them. No decoder reports them as verified.
//!
//! `doc/format2-codecs.md` maps each structure to its tests.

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
pub mod node;
pub mod orphan;
pub mod siphash;
mod slotted;
pub mod xxh64;

pub use envelope::Context;
pub use error::{Error, Field, Problem, Structure};
