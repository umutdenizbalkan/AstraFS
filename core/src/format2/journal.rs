// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Journal version 5: the codecs of META2a and the **provisional** engine
//! of META2b.
//!
//! [`tail`], [`descriptor`] and [`image`] are pure validators. [`scan`] is
//! phase 1 of recovery and the diagnostic check, [`recover`] is phase 2, and
//! [`writer`] commits and checkpoints. The engine works on one group and on
//! images that the caller built. It knows no tree algorithm, no name and no
//! allocator; those belong to META2c. Hybrid data images stay disabled.
//!
//! `doc/format2-journal.md` records what the engine promises after one fault
//! (Q6 and Q7) and the window that stays open for the newest transaction.

pub mod descriptor;
pub mod image;
pub(crate) mod images;
mod install;
pub mod recover;
pub mod scan;
pub mod storage;
pub mod tail;
pub mod writer;

pub use install::{Step, Traffic};
