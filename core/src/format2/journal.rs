// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Journal version 5 codecs: tail records, descriptors and image checks.
//!
//! These are pure validators. They judge the bytes of two tail slots, of
//! the block at an expected ring position and of a transaction's images.
//! The replay engine, the decision table, installation, checkpoints, the
//! fence and the Q6 and Q7 policies belong to META2b and later reviews.

pub mod descriptor;
pub mod image;
pub mod tail;
