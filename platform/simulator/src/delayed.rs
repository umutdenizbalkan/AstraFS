// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Reads that finish when the test says so (AFS-KCORE1a).
//!
//! A [`DelayedReads`] owns the requests that lookups have handed out, with their pages.
//! It has no thread and no clock. The caller says which request the device serves next, and
//! which one completes next. Both can come in any order, also one long after the other, so
//! that a write can reach the device in between. Every read is one of the [`Simulator`],
//! with its trace and its faults.

use crate::{SimError, Simulator};
use astrafs_core::{
    BLOCK_SIZE, Block, ReadBlocks,
    format2::tree::resume::{Completion, Request},
};
use std::borrow::BorrowMut;

struct Read<B> {
    request: Request<B>,
    /// What the device has said, once it has served the request.
    served: Option<Result<(), SimError>>,
}

/// The reads in flight, oldest first.
pub struct DelayedReads<B> {
    reads: Vec<Read<B>>,
}

impl<B> Default for DelayedReads<B> {
    fn default() -> Self {
        Self { reads: Vec::new() }
    }
}

impl<B: BorrowMut<Block>> DelayedReads<B> {
    /// Take a request. Nothing happens on the device yet.
    pub fn submit(&mut self, request: Request<B>) {
        self.reads.push(Read {
            request,
            served: None,
        });
    }

    /// The blocks that are asked for, oldest first.
    pub fn blocks(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.reads.iter().map(|r| r.request.block())
    }

    pub fn len(&self) -> usize {
        self.reads.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reads.is_empty()
    }

    /// Let the device fill the page of the request at `index`, once. It does not complete.
    pub fn serve(&mut self, device: &mut Simulator, index: usize) {
        let read = &mut self.reads[index];
        if read.served.is_none() {
            let block = read.request.block();
            let page = read.request.page_mut().borrow_mut();
            read.served = Some(device.read(block, page));
        }
    }

    /// Whether the device has already filled the page of the request at `index`, or failed to.
    pub fn is_served(&self, index: usize) -> bool {
        self.reads[index].served.is_some()
    }

    /// Complete the request at `index`. The device serves it now if it has not.
    pub fn complete(&mut self, device: &mut Simulator, index: usize) -> Completion<B, SimError> {
        self.serve(device, index);
        let Read { request, served } = self.reads.remove(index);
        match served {
            Some(Err(error)) => request.failed(error),
            _ => {
                let block = request.block();
                request.filled(block, BLOCK_SIZE)
            }
        }
    }

    /// Take a request out, to complete it in another way.
    pub fn take(&mut self, index: usize) -> Request<B> {
        self.reads.remove(index).request
    }

    /// Wait for all of them at a shutdown, oldest first. Nobody gets a result.
    pub fn drain(&mut self, device: &mut Simulator) -> Vec<B> {
        let count = self.reads.len();
        (0..count)
            .map(|_| self.complete(device, 0).into_page())
            .collect()
    }
}
