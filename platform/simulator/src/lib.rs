// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Sparse, deterministic block device. Only an Image crosses a power cycle.
//! There are no files, clocks, background workers or probabilistic faults.
#![forbid(unsafe_code)]

use std::{collections::BTreeMap, sync::Arc};

pub mod delayed;

use astrafs_core::{
    BLOCK_SIZE, Block, BlockDevice, FreshImage, Geometry, GeometryError, ReadBlocks,
};

// Shared until written, so cloning an image copies no block.
type Blocks = BTreeMap<u64, Arc<Block>>;

/// Immutable outside this crate. Unwritten blocks read as zeros.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    geometry: Geometry,
    blocks: Blocks,
}

impl Image {
    /// The stable bytes of one block, without a device or a trace entry.
    pub fn block(&self, block: u64) -> Result<Block, SimError> {
        self.geometry
            .byte_offset(block)
            .map_err(SimError::Geometry)?;
        Ok(self.blocks.get(&block).map_or([0; BLOCK_SIZE], |b| **b))
    }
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
    /// The system stops at this operation and the device keeps its cache.
    /// See [`Simulator::restart`].
    Halt(Edge),
    /// Acknowledge the write and store it at this block instead.
    Misdirect(u64),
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
    /// The system stopped, but the device still has power.
    Halted,
    MisdirectNeedsWrite,
}

enum Scheduled {
    Single(Fault),
    FlushCut(BTreeMap<u64, u8>),
    Cut(BTreeMap<u64, u8>),
    FlushFailure(BTreeMap<u64, u8>),
    LyingFlush(Vec<u64>),
}

pub struct Simulator {
    durable: Image,
    pending: Blocks,
    /// Acknowledged by a flush that did not persist them. Reads return them
    /// until power is lost, and no later flush saves them.
    phantom: Blocks,
    fresh: bool,
    powered: bool,
    halted: bool,
    trace: Vec<Operation>,
    fault: Option<(usize, Scheduled)>,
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
            phantom: Blocks::new(),
            fresh: false,
            powered: true,
            halted: false,
            trace: Vec::new(),
            fault: None,
        }
    }

    /// Disconnect without flushing. Only stable bytes and capacity leave the device.
    pub fn into_durable(self) -> Image {
        self.durable
    }

    /// What a power loss now would leave. This is no I/O, and is not in the trace.
    pub const fn durable(&self) -> &Image {
        &self.durable
    }

    /// Start the system again after [`Fault::Halt`] or a plain kernel crash,
    /// without a power loss: the device cache survives, unflushed. The trace,
    /// faults and freshness do not.
    pub fn restart(self) -> Self {
        Self {
            pending: self.pending,
            phantom: self.phantom,
            powered: self.powered,
            ..Self::reopen(self.durable)
        }
    }

    /// The blocks written since the last flush, in address order.
    pub fn pending(&self) -> impl Iterator<Item = u64> + '_ {
        self.pending.keys().copied()
    }

    /// Attempted operations, including the one that faulted.
    pub fn trace(&self) -> &[Operation] {
        &self.trace
    }

    /// Arm one fault at an absolute zero-based trace index, including capacity.
    /// A format on a new device uses indices 1..=4 for write, flush, write, flush.
    pub fn inject_at(&mut self, index: usize, fault: Fault) -> Result<(), SimError> {
        if let Fault::Tear(n) = fault
            && n > BLOCK_SIZE
        {
            return Err(SimError::InvalidPrefix(n));
        }
        self.schedule(index, Scheduled::Single(fault))
    }

    /// Cut power during this flush, persisting only selected sectors of
    /// the latest pending block values. Bit i selects bytes 512*i..512*(i+1).
    /// Omitted blocks lose all pending bytes. No successful flush is weakened.
    pub fn inject_flush_cut_at(
        &mut self,
        index: usize,
        sectors: &[(u64, u8)],
    ) -> Result<(), SimError> {
        let selected = self.select(sectors)?;
        self.schedule(index, Scheduled::FlushCut(selected))
    }

    /// Cut power just before this operation, of any kind, persisting only the
    /// selected sectors as [`Self::inject_flush_cut_at`] does. Between two
    /// writes of one block this can keep the earlier version.
    pub fn inject_cut_at(&mut self, index: usize, sectors: &[(u64, u8)]) -> Result<(), SimError> {
        let selected = self.select(sectors)?;
        self.schedule(index, Scheduled::Cut(selected))
    }

    /// Fail this flush with an I/O error and keep the power. The selected
    /// sectors become durable and the rest of the cache is lost.
    pub fn inject_flush_failure_at(
        &mut self,
        index: usize,
        sectors: &[(u64, u8)],
    ) -> Result<(), SimError> {
        let selected = self.select(sectors)?;
        self.schedule(index, Scheduled::FlushFailure(selected))
    }

    /// Acknowledge this flush without persisting these pending blocks. Reads
    /// return them until power is lost.
    pub fn inject_lying_flush_at(&mut self, index: usize, lost: &[u64]) -> Result<(), SimError> {
        self.schedule(index, Scheduled::LyingFlush(lost.to_vec()))
    }

    fn select(&self, sectors: &[(u64, u8)]) -> Result<BTreeMap<u64, u8>, SimError> {
        let mut selected = BTreeMap::new();
        for &(block, mask) in sectors {
            self.durable
                .geometry
                .byte_offset(block)
                .map_err(SimError::Geometry)?;
            if selected.insert(block, mask).is_some() {
                return Err(SimError::InvalidSchedule);
            }
        }
        Ok(selected)
    }

    fn schedule(&mut self, index: usize, fault: Scheduled) -> Result<(), SimError> {
        if !self.powered {
            return Err(SimError::PoweredOff);
        }
        if self.fault.is_some() || index < self.trace.len() {
            return Err(SimError::InvalidSchedule);
        }
        self.fault = Some((index, fault));
        Ok(())
    }

    /// Persist the selected sectors of the pending blocks.
    fn persist(&mut self, sectors: BTreeMap<u64, u8>) -> Result<(), SimError> {
        // Validate all targets first. A bad script must never persist a subset.
        if sectors.keys().any(|n| !self.pending.contains_key(n)) {
            return Err(SimError::InvalidSchedule);
        }
        for (block, mask) in sectors {
            if mask == 0 {
                continue;
            }
            let written = &self.pending[&block];
            let stable = self
                .durable
                .blocks
                .entry(block)
                .or_insert_with(|| Arc::new([0; BLOCK_SIZE]));
            let stable = Arc::make_mut(stable);
            for (i, sector) in stable.as_chunks_mut::<512>().0.iter_mut().enumerate() {
                if mask & (1 << i) != 0 {
                    sector.copy_from_slice(&written[i * 512..(i + 1) * 512]);
                }
            }
        }
        Ok(())
    }

    fn cut_with(&mut self, sectors: BTreeMap<u64, u8>) -> SimError {
        match self.persist(sectors) {
            Ok(()) => self.cut_power(),
            Err(e) => e,
        }
    }

    fn lying_flush(&mut self, lost: &[u64]) -> Result<(), SimError> {
        if lost.iter().any(|n| !self.pending.contains_key(n)) {
            return Err(SimError::InvalidSchedule);
        }
        for block in lost {
            if let Some(bytes) = self.pending.remove(block) {
                self.phantom.insert(*block, bytes);
            }
        }
        self.persist_all();
        Ok(())
    }

    fn persist_all(&mut self) {
        self.durable.blocks.append(&mut self.pending);
    }

    fn cut_power(&mut self) -> SimError {
        self.powered = false;
        self.pending.clear();
        self.phantom.clear();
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
        if self.halted {
            return Err(SimError::Halted);
        }
        let index = self.trace.len();
        self.trace.push(op);
        let Some((_, fault)) = self.fault.take_if(|(at, _)| *at == index) else {
            return effect(self);
        };
        let fault = match fault {
            Scheduled::Single(fault) => fault,
            Scheduled::Cut(sectors) => return Err(self.cut_with(sectors)),
            _ if op != Operation::Flush => return Err(SimError::InvalidSchedule),
            Scheduled::FlushCut(sectors) => return Err(self.cut_with(sectors)),
            Scheduled::FlushFailure(sectors) => {
                self.persist(sectors)?;
                self.pending.clear();
                self.phantom.clear();
                return Err(SimError::InjectedIo);
            }
            Scheduled::LyingFlush(lost) => {
                self.lying_flush(&lost)?;
                // A flush has no result beyond success.
                return effect(self);
            }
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
            Fault::Halt(edge) => {
                if edge == Edge::After {
                    effect(self)?;
                }
                self.halted = true;
                Err(SimError::Halted)
            }
            Fault::Misdirect(to) => {
                let Operation::Write(block) = op else {
                    return Err(SimError::MisdirectNeedsWrite);
                };
                self.durable
                    .geometry
                    .byte_offset(to)
                    .map_err(SimError::Geometry)?;
                let before = self.pending.get(&block).cloned();
                let result = effect(self)?;
                let moved = match before {
                    Some(bytes) => self.pending.insert(block, bytes),
                    None => self.pending.remove(&block),
                };
                if let Some(bytes) = moved {
                    self.pending.insert(to, bytes);
                }
                Ok(result)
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
                        .or_insert_with(|| Arc::new([0; BLOCK_SIZE]));
                    Arc::make_mut(stable)[..n].copy_from_slice(&written[..n]);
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
                .or_else(|| s.phantom.get(&block))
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
            s.phantom.remove(&block);
            s.pending.insert(block, Arc::new(*data));
            Ok(())
        })
    }

    fn flush(&mut self) -> Result<(), SimError> {
        self.execute(Operation::Flush, |s| {
            s.persist_all();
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
