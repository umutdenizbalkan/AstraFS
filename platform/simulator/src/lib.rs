// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Sparse, deterministic block device. Only an Image crosses a power cycle.
//! There are no files, clocks, background workers or probabilistic faults.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, GeometryError, ReadBlocks,
};

type Blocks = BTreeMap<u64, Box<Block>>;

/// Immutable outside this crate. Unwritten blocks read as zeros.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    geometry: Geometry,
    blocks: Blocks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Capacity,
    Read(u64),
    Write(u64),
    Flush,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Before,
    After,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Io(Edge),
    PowerCut(Edge),
    /// Persist only this many leading bytes of the targeted write, then cut power.
    Tear(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimError {
    Geometry(GeometryError),
    InvalidSchedule,
    InvalidPrefix(usize),
    TearNeedsWrite,
    InjectedIo,
    PowerLoss,
    PoweredOff,
}

pub struct Simulator {
    durable: Image,
    pending: Blocks,
    fresh: bool,
    powered: bool,
    trace: Vec<Operation>,
    fault: Option<(usize, Fault)>,
}

impl Simulator {
    /// All blocks are logically zero. Allocation is proportional to written data.
    pub fn new(blocks: u64) -> Result<Self, GeometryError> {
        let image = Image {
            geometry: Geometry::new(blocks)?,
            blocks: Blocks::new(),
        };
        Ok(Self {
            fresh: true,
            ..Self::reopen(image)
        })
    }

    /// No pending writes, trace, faults or freshness survive a reopen.
    pub fn reopen(durable: Image) -> Self {
        Self {
            durable,
            pending: Blocks::new(),
            fresh: false,
            powered: true,
            trace: Vec::new(),
            fault: None,
        }
    }

    /// Disconnect without flushing. Only stable bytes and capacity leave the device.
    pub fn into_durable(self) -> Image {
        self.durable
    }

    /// Attempted operations, including the one that faulted.
    pub fn trace(&self) -> &[Operation] {
        &self.trace
    }

    /// Arm one fault at an absolute zero-based trace index, including capacity.
    /// A format on a new device uses indices 1..=4 for write, flush, write, flush.
    pub fn inject_at(&mut self, index: usize, fault: Fault) -> Result<(), SimError> {
        if !self.powered {
            return Err(SimError::PoweredOff);
        }
        if self.fault.is_some() || index < self.trace.len() {
            return Err(SimError::InvalidSchedule);
        }
        if let Fault::Tear(n) = fault
            && n > BLOCK_SIZE
        {
            return Err(SimError::InvalidPrefix(n));
        }
        self.fault = Some((index, fault));
        Ok(())
    }

    fn cut_power(&mut self) -> SimError {
        self.powered = false;
        self.pending.clear();
        SimError::PowerLoss
    }

    /// Route every device operation through the same fault boundaries. A failure
    /// after the effect simulates an acknowledgement that never reaches the caller.
    fn execute<T>(
        &mut self,
        op: Operation,
        effect: impl FnOnce(&mut Self) -> Result<T, SimError>,
    ) -> Result<T, SimError> {
        if !self.powered {
            return Err(SimError::PoweredOff);
        }
        let index = self.trace.len();
        self.trace.push(op);
        let Some((_, fault)) = self.fault.take_if(|(at, _)| *at == index) else {
            return effect(self);
        };
        match fault {
            Fault::Io(Edge::Before) => Err(SimError::InjectedIo),
            Fault::PowerCut(Edge::Before) => Err(self.cut_power()),
            Fault::Io(Edge::After) => {
                effect(self)?;
                Err(SimError::InjectedIo)
            }
            Fault::PowerCut(Edge::After) => {
                effect(self)?;
                Err(self.cut_power())
            }
            Fault::Tear(n) => {
                let Operation::Write(block) = op else {
                    return Err(SimError::TearNeedsWrite);
                };
                effect(self)?;
                if n != 0 {
                    let written = self.pending.get(&block).ok_or(SimError::TearNeedsWrite)?;
                    let stable = self
                        .durable
                        .blocks
                        .entry(block)
                        .or_insert_with(|| Box::new([0; BLOCK_SIZE]));
                    stable[..n].copy_from_slice(&written[..n]);
                }
                Err(self.cut_power())
            }
        }
    }
}

impl ReadBlocks for Simulator {
    type Error = SimError;

    fn capacity(&mut self) -> Result<u64, SimError> {
        self.execute(Operation::Capacity, |s| Ok(s.durable.geometry.blocks()))
    }

    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.execute(Operation::Read(block), |s| {
            s.durable
                .geometry
                .byte_offset(block)
                .map_err(SimError::Geometry)?;
            match s
                .pending
                .get(&block)
                .or_else(|| s.durable.blocks.get(&block))
            {
                Some(bytes) => out.copy_from_slice(bytes.as_ref()),
                None => out.fill(0),
            }
            Ok(())
        })
    }
}

impl BlockDevice for Simulator {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.execute(Operation::Write(block), |s| {
            s.durable
                .geometry
                .byte_offset(block)
                .map_err(SimError::Geometry)?;
            s.fresh = false;
            s.pending.insert(block, Box::new(*data));
            Ok(())
        })
    }

    fn flush(&mut self) -> Result<(), SimError> {
        self.execute(Operation::Flush, |s| {
            s.durable.blocks.append(&mut s.pending);
            Ok(())
        })
    }
}

impl FreshImage for Simulator {
    fn claim_fresh(&mut self) -> Result<bool, SimError> {
        if !self.powered {
            return Err(SimError::PoweredOff);
        }
        Ok(std::mem::take(&mut self.fresh))
    }
}
