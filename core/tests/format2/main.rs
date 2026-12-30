// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Provisional format 2 codecs (META2a): published vectors, goldens,
//! malformed input and the refusal of other versions. See
//! `doc/format2-codecs.md` for the matrix from structures to these tests.

mod blocks;
mod decoders;
mod fixtures;
mod header;
mod journal;
mod rules;
mod support;
mod versions;
