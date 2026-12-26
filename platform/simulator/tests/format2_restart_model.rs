// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A search over all restarts of one journal within small bounds, written from the
//! rules in `doc/format1.md`. It uses no code of the core: it judges the rules, and
//! the tests of `format2` judge the code.
//!
//! A transaction has one or two metadata images, and with `DATA_CHECK` it can have a
//! data block outside the ring. A power cut keeps, drops or tears each write since the
//! last flush. A kernel crash keeps the issued writes in the device cache, where the
//! next recovery reads them. A fault turns one durable block of the ring or the
//! tails into garbage or into its previous durable content.
//!
//! With `direct` there is also a file of one block and direct data, in both commit
//! orders. A transaction overwrites it into another block, frees it or leaves it
//! alone, so data can go into a block that an earlier transaction has freed. The
//! rule `F` keeps the blocks that the newest transaction freed from new data until
//! the next commit has returned or a checkpoint is complete.
//!
//! The small runs are tests. `RESTART_MODEL="GMH data faults=2 ring=7 commits=3
//! checkpoints=1 crashes=4" cargo test --release --test format2_restart_model -- one
//! --ignored --nocapture` runs any other. `crashes=0` means no limit, `nokernel` leaves
//! kernel crashes out, `first` stops at the first
//! violation, and `late` allows a fault only after the last crash.

use std::collections::BTreeMap;

const TAILS: usize = 4;
const CELLS: usize = TAILS + 9;
const GARBAGE: u32 = 1;
const DESCRIPTOR: u32 = 2;
const IMAGE: u32 = 3;
const TAIL: u32 = 4;
const TORN: u8 = 15;
/// Blocks outside the ring. Without `direct` only the first is in use.
const BLOCKS: usize = 3;
/// With `direct`: what a descriptor says about the file. `1 + b` puts it into `b`.
const FREES: u8 = 1 + BLOCKS as u8;
/// The contents that the file has before the first transaction.
const FIRST: u8 = 14;

/// Fields of the lengths `W`, packed above three bits of type.
fn pack<const N: usize>(kind: u32, widths: [u32; N], fields: [u8; N]) -> u32 {
    let (mut out, mut at) = (kind, 3);
    for (width, field) in widths.into_iter().zip(fields) {
        assert!(u32::from(field) < 1 << width, "a counter leaves the model");
        out |= u32::from(field) << at;
        at += width;
    }
    out
}

fn unpack<const N: usize>(block: u32, widths: [u32; N]) -> [u8; N] {
    let mut at = 3;
    widths.map(|width| {
        at += width;
        (block >> (at - width) & ((1 << width) - 1)) as u8
    })
}

const fn kind(block: u32) -> u32 {
    block & 7
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Tail {
    k: u8,
    c: u8,
    next: u8,
    chain: u8,
    epoch: u8,
    floor: u8,
}

impl Tail {
    const WIDTHS: [u32; 6] = [6, 4, 4, 4, 5, 4];
    fn block(self) -> u32 {
        let f = [
            self.k, self.c, self.next, self.chain, self.epoch, self.floor,
        ];
        pack(TAIL, Self::WIDTHS, f)
    }
    fn read(block: u32) -> Option<Self> {
        let [k, c, next, chain, epoch, floor] = unpack(block, Self::WIDTHS);
        (kind(block) == TAIL).then_some(Self {
            k,
            c,
            next,
            chain,
            epoch,
            floor,
        })
    }
}

/// `id` is the attempt that wrote it, and stands for its checksum. No rule but the
/// chain may use it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Descriptor {
    epoch: u8,
    sequence: u8,
    chain: u8,
    id: u8,
    images: u8,
    /// Zero, or the bytes that the data block has to hold. With `direct`: what
    /// happens to the file. The new contents are then `id`.
    data: u8,
}

impl Descriptor {
    const WIDTHS: [u32; 6] = [5, 4, 4, 4, 2, 3];
    fn block(self) -> u32 {
        let f = [
            self.epoch,
            self.sequence,
            self.chain,
            self.id,
            self.images,
            self.data,
        ];
        pack(DESCRIPTOR, Self::WIDTHS, f)
    }
    fn read(block: u32) -> Option<Self> {
        let [epoch, sequence, chain, id, images, data] = unpack(block, Self::WIDTHS);
        (kind(block) == DESCRIPTOR).then_some(Self {
            epoch,
            sequence,
            chain,
            id,
            images,
            data,
        })
    }
}

/// An image names its transaction and its home, and not the attempt. So an old attempt
/// could pass with the images of a new one, as it can in the real layout.
/// With `direct` the images hold the mapping of the file, so attempts differ.
fn image(sequence: u8, index: u8, attempt: u8) -> u32 {
    pack(IMAGE, [4, 2, 4], [sequence, index, attempt])
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Cell {
    durable: u32,
    before: u32,
    /// Written and not flushed. Zero is nothing, since no write leaves a blank block.
    cached: u32,
}

impl Cell {
    fn seen(self) -> u32 {
        if self.cached == 0 {
            self.durable
        } else {
            self.cached
        }
    }
    fn persist(&mut self, block: u32) {
        self.before = self.durable;
        self.durable = block;
        self.cached = 0;
    }
}

/// A home, or the data block outside the ring.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Home {
    durable: u8,
    cached: u8,
}

impl Home {
    fn seen(self) -> u8 {
        if self.cached == 0 {
            self.durable
        } else {
            self.cached
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct State {
    cells: [Cell; CELLS],
    homes: [Home; 2],
    data: [Home; BLOCKS],
    running: bool,
    /// The history that a user knows. Nothing in recovery may read it.
    acknowledged: u8,
    ids: [u8; 10],
    images: [u8; 10],
    contents: [u8; 10],
    /// With `direct`: the file after each transaction. Zero is no block, else its
    /// block plus one above four bits of contents.
    files: [u8; 10],
    /// An attempt at the next sequence whose flush did not return.
    doubt: Descriptor,
    /// Sequences up to here can be proved: named by a tail or a floor that was flushed.
    proven: u8,
    attempts: u8,
    checkpoints: u8,
    crashes: u8,
    faults: u8,
    may_fail: bool,
    /// Memory of the writer.
    tail: Tail,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    Cell(usize),
    Home(usize),
    Data(usize),
}
type Write = (Place, u32);

#[derive(Clone, Copy, Debug)]
struct Rules {
    gap: bool,
    mirror: bool,
    heal: bool,
    data: bool,
    /// A file with direct data.
    direct: bool,
    /// What the newest transaction freed takes no data yet.
    hold: bool,
    ring: u8,
    commits: u8,
    checkpoints: u8,
    /// Zero is no limit.
    crashes: u8,
    /// All faults of a history. The next one needs a completed recovery after the last.
    faults: u8,
    kernel: bool,
    /// Stop at the first violation.
    first: bool,
    /// No fault before the last crash.
    late: bool,
}

#[derive(Default)]
struct Found {
    states: usize,
    recoveries: usize,
    repairs: usize,
    refusals: BTreeMap<&'static str, usize>,
    window: usize,
    data_window: usize,
    false_refusals: usize,
    violations: BTreeMap<&'static str, (usize, String)>,
}

/// Open addressing over 128-bit hashes. A collision could hide a state. With 2^28
/// states its chance is below 2^-70.
struct Seen {
    slots: Vec<(u64, u64)>,
    count: usize,
}

impl Seen {
    fn new() -> Self {
        Self {
            slots: vec![(0, 0); 1 << 16],
            count: 0,
        }
    }
    fn add(&mut self, key: (u64, u64)) -> bool {
        if self.count * 10 > self.slots.len() * 7 {
            let old = std::mem::take(&mut self.slots);
            self.slots = vec![(0, 0); old.len() * 2];
            self.count = 0;
            for key in old.into_iter().filter(|k| k.0 != 0) {
                self.put(key);
            }
        }
        self.put(key)
    }
    fn put(&mut self, key: (u64, u64)) -> bool {
        let mask = self.slots.len() - 1;
        let mut at = key.0 as usize & mask;
        while self.slots[at].0 != 0 {
            if self.slots[at] == key {
                return false;
            }
            at = (at + 1) & mask;
        }
        self.slots[at] = key;
        self.count += 1;
        true
    }
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

struct Search {
    rules: Rules,
    seen: Seen,
    stack: Vec<(State, u32)>,
    /// Parent and name of each step, for the report of a violation.
    steps: Vec<(u32, &'static str)>,
    at: u32,
    traced: bool,
    found: Found,
}

enum Verdict {
    Refuse(&'static str),
    Accept(Accepted),
}

struct Accepted {
    tail: Tail,
    list: Vec<Descriptor>,
    /// The newest one was dropped because its data did not arrive.
    dropped_for_data: bool,
    /// Installed although its data failed.
    damaged: Vec<Descriptor>,
}

impl Search {
    fn new(rules: Rules, traced: bool) -> Self {
        Self {
            rules,
            seen: Seen::new(),
            stack: Vec::new(),
            steps: vec![(0, "format")],
            at: 0,
            traced,
            found: Found::default(),
        }
    }

    fn tails(&self) -> usize {
        if self.rules.mirror { 4 } else { 2 }
    }

    fn run(mut self) -> Found {
        let mut state = State {
            acknowledged: 1,
            proven: 1,
            may_fail: self.rules.faults > 0,
            ..State::default()
        };
        state.homes = [Home {
            durable: 1,
            cached: 0,
        }; 2];
        if self.rules.direct {
            state.data[0].durable = FIRST;
            state.files[1] = 1 << 4 | FIRST;
        }
        let first = Tail {
            k: 1,
            c: 1,
            ..Tail::default()
        };
        for (place, block) in self.publication(first) {
            let Place::Cell(at) = place else { panic!() };
            state.cells[at].durable = block;
        }
        self.push(state, "format");
        while let Some((state, at)) = self.stack.pop() {
            if self.rules.first && !self.found.violations.is_empty() {
                break;
            }
            self.at = at;
            self.found.states += 1;
            if state.running {
                self.write(&state);
            } else {
                self.restart(&state);
            }
        }
        self.found
    }

    fn violation(&mut self, what: &'static str) {
        let mut trace = Vec::new();
        let mut at = self.at;
        while self.traced && at != 0 {
            trace.push(self.steps[at as usize].1);
            at = self.steps[at as usize].0;
        }
        trace.reverse();
        let entry = self.found.violations.entry(what).or_default();
        entry.0 += 1;
        let trace = trace.join(" > ");
        if entry.1.is_empty() || trace.len() < entry.1.len() {
            entry.1 = trace;
        }
    }

    /// Counts of publications and epochs only matter by their order and by steps of one.
    /// So all are taken from the oldest tail that is still there. A descriptor older than
    /// each tail can only end a scan, as garbage does.
    fn plain(&self, state: &mut State) {
        let more = state.faults < self.rules.faults;
        for cell in &mut state.cells {
            if !more {
                cell.before = 0;
            }
        }
        let all = |state: &State| -> Vec<Tail> {
            let cells = state.cells[..TAILS].iter();
            cells
                .flat_map(|c| [c.durable, c.before, c.cached])
                .filter_map(Tail::read)
                .collect()
        };
        let tails = all(state);
        let Some(epoch) = tails.iter().map(|t| t.epoch).min() else {
            return;
        };
        let k = (tails.iter().map(|t| t.k).min().unwrap() - 1) / 2 * 2;
        for (at, cell) in state.cells.iter_mut().enumerate() {
            for block in [&mut cell.durable, &mut cell.before, &mut cell.cached] {
                if at < TAILS {
                    if let Some(mut tail) = Tail::read(*block) {
                        tail.k -= k;
                        tail.epoch -= epoch;
                        *block = tail.block();
                    }
                } else if let Some(mut d) = Descriptor::read(*block) {
                    *block = if d.epoch < epoch {
                        GARBAGE
                    } else {
                        d.epoch -= epoch;
                        d.block()
                    };
                }
            }
        }
        if state.running {
            state.tail.k -= k;
            state.tail.epoch -= epoch;
        } else {
            state.tail = Tail::default();
            state.doubt.epoch = 0;
        }
    }

    fn push(&mut self, mut state: State, step: &'static str) {
        self.plain(&mut state);
        let (mut a, mut b) = (0x9e37_79b9_7f4a_7c15_u64, 0x0123_4567_89ab_cdef_u64);
        let mut add = |x: u64| {
            a = mix(a ^ x).wrapping_add(0x9e37);
            b = mix(b.wrapping_add(x.wrapping_mul(0x100_0000_01b3))) ^ b.rotate_left(7);
        };
        for cell in &state.cells {
            add(u64::from(cell.durable) << 32 | u64::from(cell.before));
            add(cell.cached.into());
        }
        let flags = u8::from(state.running) | u8::from(state.may_fail) << 1;
        let homes = state.homes.into_iter().chain(state.data);
        let homes = homes.map(|h| h.durable << 4 | h.cached);
        let counts = [
            state.acknowledged,
            state.proven,
            state.attempts,
            state.checkpoints,
            state.crashes,
            state.faults,
            flags,
        ];
        let words = [state.tail.block(), state.doubt.block()].map(u32::to_le_bytes);
        let bytes: Vec<u8> = homes
            .chain(counts)
            .chain(state.ids)
            .chain(state.images)
            .chain(state.contents)
            .chain(state.files)
            .chain(words.into_iter().flatten())
            .collect();
        for eight in bytes.chunks(8) {
            add(eight.iter().fold(0, |x, b| x << 8 | u64::from(*b)));
        }
        if !self.seen.add((a | 1, b)) {
            return;
        }
        let mut at = 0;
        if self.traced {
            at = self.steps.len() as u32;
            self.steps.push((self.at, step));
        }
        self.stack.push((state, at));
    }

    /// Where a tail goes: the slot of its parity, and its mirror.
    fn publication(&self, tail: Tail) -> Vec<Write> {
        let slot = usize::from(tail.k & 1);
        let all = [slot, slot + 2];
        let count = self.tails() / 2;
        let block = tail.block();
        all[..count]
            .iter()
            .map(|i| (Place::Cell(*i), block))
            .collect()
    }

    /// Issue writes and flush. Every way to stop in between is a state of its own.
    fn issue(&mut self, state: &mut State, writes: &[Write], step: &'static str) {
        self.flushed(state);
        for choice in 0..3_u32.pow(writes.len() as u32) {
            // A power cut: each write is absent, durable or torn.
            let mut cut = *state;
            let mut kernel = Some(*state);
            let mut rest = choice;
            for (place, block) in writes {
                let how = rest % 3;
                rest /= 3;
                match (place, how) {
                    (_, 0) => {}
                    (Place::Cell(at), 1) => cut.cells[*at].persist(*block),
                    (Place::Cell(at), _) => cut.cells[*at].persist(GARBAGE),
                    (Place::Home(at), 1) => cut.homes[*at].durable = *block as u8,
                    (Place::Home(at), _) => cut.homes[*at].durable = TORN,
                    (Place::Data(at), 1) => cut.data[*at].durable = *block as u8,
                    (Place::Data(at), _) => cut.data[*at].durable = TORN,
                }
                // A kernel crash: each write is absent or whole in the cache.
                match (&mut kernel, place, how) {
                    (_, _, 0) | (None, ..) => {}
                    (Some(k), Place::Cell(at), 1) => k.cells[*at].cached = *block,
                    (Some(k), Place::Home(at), 1) => k.homes[*at].cached = *block as u8,
                    (Some(k), Place::Data(at), 1) => k.data[*at].cached = *block as u8,
                    _ => kernel = None,
                }
            }
            self.down(cut, step);
            if self.rules.kernel
                && choice != 0
                && let Some(kernel) = kernel
            {
                self.down(kernel, "kernel crash");
            }
        }
        for (place, block) in writes {
            match place {
                Place::Cell(at) => state.cells[*at].persist(*block),
                Place::Home(at) => state.homes[*at].durable = *block as u8,
                Place::Data(at) => state.data[*at].durable = *block as u8,
            }
        }
    }

    fn flushed(&self, state: &State) {
        assert!(
            state.cells.iter().all(|c| c.cached == 0),
            "written before the fence"
        );
    }

    fn down(&mut self, mut state: State, step: &'static str) {
        if self.rules.crashes != 0 {
            if state.crashes == self.rules.crashes {
                return;
            }
            state.crashes += 1;
        }
        state.running = false;
        self.push(state, step);
    }

    fn spans(state: &State, from: u8, to: u8) -> u8 {
        (from..=to).map(|s| 1 + state.images[usize::from(s)]).sum()
    }

    /// The writer runs: it stops, commits or takes a checkpoint.
    fn write(&mut self, state: &State) {
        self.down(*state, "idle crash");
        let ring = self.rules.ring;
        let tail = state.tail;
        let live = tail.c + 1..=state.acknowledged;
        let used = Self::spans(state, tail.c + 1, state.acknowledged);
        let sequence = state.acknowledged + 1;
        if state.attempts < self.rules.commits {
            let contents: &[u8] = match (self.rules.direct, self.rules.data) {
                (true, _) => &[0, 1, 2, 3, FREES],
                (false, true) => &[0, 1, 2],
                (false, false) => &[0],
            };
            let taken = live.clone().any(|s| state.contents[usize::from(s)] != 0);
            for images in 1..=2 {
                for data in contents {
                    let allowed = match self.rules.direct {
                        true => self.allows(state, live.clone(), *data),
                        false => *data == 0 || !taken,
                    };
                    if !allowed || used + 1 + images > ring {
                        continue;
                    }
                    let mut next = *state;
                    next.attempts += 1;
                    let descriptor = Descriptor {
                        epoch: tail.epoch,
                        sequence,
                        chain: match live.is_empty() {
                            true => tail.chain,
                            false => state.ids[usize::from(state.acknowledged)],
                        },
                        id: next.attempts,
                        images,
                        data: *data,
                    };
                    let at = |i: u8| TAILS + usize::from((tail.next + used + i) % ring);
                    let mut writes = vec![(Place::Cell(at(0)), descriptor.block())];
                    for i in 0..images {
                        writes.push((Place::Cell(at(1 + i)), self.image(&descriptor, i)));
                    }
                    let mut first = Vec::new();
                    if self.rules.direct {
                        if (1..FREES).contains(data) {
                            let block = Place::Data(usize::from(*data) - 1);
                            first.push((block, descriptor.id.into()));
                        }
                    } else if *data != 0 {
                        first.push((Place::Data(0), (*data).into()));
                    }
                    if self.rules.data {
                        writes.append(&mut first);
                    } else if !first.is_empty() {
                        self.issue(&mut next, &first, "cut in data");
                    }
                    next.doubt = descriptor;
                    self.issue(&mut next, &writes, "cut in commit");
                    next.doubt = Descriptor::default();
                    self.learn(&mut next, descriptor);
                    self.push(next, "commit");
                }
            }
        }
        if state.checkpoints < self.rules.checkpoints && !live.is_empty() {
            let mut next = *state;
            next.checkpoints += 1;
            let floor = Tail {
                k: tail.k + 1,
                floor: state.acknowledged,
                ..tail
            };
            let writes = self.publication(floor);
            self.issue(&mut next, &writes, "cut in floor");
            next.proven = state.acknowledged;
            let homes = Self::homes(state, live);
            self.issue(&mut next, &homes, "cut in homes");
            next.tail = Tail {
                k: tail.k + 2,
                c: state.acknowledged,
                next: (tail.next + used) % ring,
                chain: state.ids[usize::from(state.acknowledged)],
                epoch: tail.epoch,
                floor: 0,
            };
            let writes = self.publication(next.tail);
            self.issue(&mut next, &writes, "cut in checkpoint tail");
            self.push(next, "checkpoint");
        }
    }

    fn image(&self, d: &Descriptor, index: u8) -> u32 {
        image(d.sequence, index, if self.rules.direct { d.id } else { 0 })
    }

    /// Whether the writer may do this to the file now.
    fn allows(&self, state: &State, live: impl Iterator<Item = u8>, data: u8) -> bool {
        let newest = state.acknowledged;
        let file = |s: u8| state.files[usize::from(s)] >> 4;
        if data == 0 || data == FREES {
            return data == 0 || file(newest) != 0;
        }
        // Copy on write: never into the block of the file.
        file(newest) != data
            && live.into_iter().all(|s| {
                let what = state.contents[usize::from(s)];
                let wrote = (1..FREES).contains(&what);
                let freed = what != 0 && file(s - 1) == data;
                let checked = self.rules.data && wrote && (what == data || freed);
                !(checked || self.rules.hold && s == newest && freed)
            })
    }

    fn learn(&self, state: &mut State, d: Descriptor) {
        let at = usize::from(d.sequence);
        if self.rules.direct {
            state.files[at] = match d.data {
                0 => state.files[at - 1],
                FREES => 0,
                block => block << 4 | d.id,
            };
        }
        state.acknowledged = d.sequence;
        (state.ids[at], state.images[at], state.contents[at]) = (d.id, d.images, d.data);
    }

    /// The newest version of each home that these transactions write.
    fn homes(state: &State, live: impl Iterator<Item = u8>) -> Vec<Write> {
        let mut newest = [0; 2];
        for s in live {
            newest[..usize::from(state.images[usize::from(s)])].fill(u32::from(s));
        }
        let all = newest.into_iter().enumerate().filter(|(_, s)| *s != 0);
        all.map(|(i, s)| (Place::Home(i), s)).collect()
    }

    fn adjacent(s: Tail, n: Tail) -> bool {
        let same = (n.c, n.next, n.chain) == (s.c, s.next, s.chain);
        if n.floor > s.floor {
            return same && n.epoch == s.epoch;
        }
        if n.floor != 0 {
            return false;
        }
        if s.floor != 0 {
            return n.c == s.floor && (n.epoch == s.epoch || n.epoch == s.epoch + 1);
        }
        same && n.epoch == s.epoch + 1
    }

    fn select(&self, state: &State) -> Result<Tail, &'static str> {
        let slots = 0..self.tails();
        let valid: Vec<Tail> = slots
            .filter_map(|i| {
                let tail = Tail::read(state.cells[i].seen())?;
                (usize::from(tail.k & 1) == i & 1).then_some(tail)
            })
            .collect();
        let newest = valid.iter().max_by_key(|t| t.k).ok_or("no tail")?;
        for tail in &valid {
            if tail.k + 1 >= newest.k && valid.iter().any(|t| t.k == tail.k && t != tail) {
                return Err("copies of a tail differ");
            }
            if tail.k == newest.k {
                continue;
            }
            if tail.k + 1 == newest.k {
                if !Self::adjacent(*tail, *newest) {
                    return Err("no adjacent publications");
                }
            } else if !self.rules.mirror {
                return Err("no adjacent publications");
            }
        }
        Ok(*newest)
    }

    /// The block at an expected position. `Ok(None)` ends the ring.
    fn expect(
        &self,
        state: &State,
        tail: &Tail,
        used: u8,
        sequence: u8,
        chain: u8,
    ) -> Result<Option<Descriptor>, &'static str> {
        let ring = self.rules.ring;
        if used == ring {
            return Ok(None);
        }
        let at = TAILS + usize::from((tail.next + used) % ring);
        let Some(d) = Descriptor::read(state.cells[at].seen()) else {
            return Ok(None);
        };
        if d.epoch > tail.epoch {
            return Err("future epoch");
        }
        if d.epoch < tail.epoch || d.sequence < sequence {
            return Ok(None);
        }
        if d.sequence > sequence {
            return match self.rules.gap {
                true => Err("a larger sequence at the expected position"),
                false => Ok(None),
            };
        }
        if d.chain != chain {
            return Err("chain conflict");
        }
        if used + 1 + d.images > ring {
            return Err("ring overlap");
        }
        Ok(Some(d))
    }

    fn classify(&self, state: &State) -> Result<Accepted, &'static str> {
        let ring = self.rules.ring;
        let tail = self.select(state)?;
        let mut out = Accepted {
            tail,
            list: Vec::new(),
            dropped_for_data: false,
            damaged: Vec::new(),
        };
        let mut used = 0;
        let mut examined = tail.c;
        let mut here = self.expect(state, &tail, 0, tail.c + 1, tail.chain)?;
        while let Some(d) = here {
            examined = d.sequence;
            let place = |i: u8| TAILS + usize::from((tail.next + used + i) % ring);
            let covered = d.sequence <= tail.floor;
            let mut images = (0..d.images).map(|i| (place(1 + i), self.image(&d, i)));
            let whole = images.all(|(at, block)| state.cells[at].seen() == block);
            if !whole && covered {
                return Err("covered image failure");
            }
            used += 1 + d.images;
            here = self.expect(state, &tail, used, d.sequence + 1, d.id)?;
            if !whole {
                if here.is_some() {
                    return Err("image failure with a successor");
                }
                break;
            }
            let arrived = match (self.rules.direct, d.data) {
                (_, 0) | (true, FREES) => true,
                (true, b) => !self.rules.data || state.data[usize::from(b) - 1].seen() == d.id,
                (false, bytes) => state.data[0].seen() == bytes,
            };
            if !arrived {
                if !covered && here.is_none() {
                    out.dropped_for_data = true;
                    break;
                }
                out.damaged.push(d);
            }
            out.list.push(d);
        }
        if self.rules.gap {
            // Every position, with the images of a discarded transaction. What an
            // accepted one holds is never above `examined`.
            for cell in state.cells.iter().skip(TAILS).take(ring.into()) {
                let Some(d) = Descriptor::read(cell.seen()) else {
                    continue;
                };
                if d.epoch > tail.epoch {
                    return Err("future epoch behind the end");
                }
                if d.epoch == tail.epoch && d.sequence > examined {
                    return Err("gap evidence");
                }
            }
        }
        let last = out.list.last().map_or(tail.c, |d| d.sequence);
        if last < tail.floor {
            return Err("covered history missing");
        }
        Ok(out)
    }

    fn verdict(&self, state: &State) -> Verdict {
        match self.classify(state) {
            Ok(accepted) => Verdict::Accept(accepted),
            Err(why) => Verdict::Refuse(why),
        }
    }

    fn restart(&mut self, state: &State) {
        self.power_cut(state);
        let early = self.rules.late && state.crashes < self.rules.crashes;
        if state.may_fail && !early && state.faults < self.rules.faults {
            self.fault(state);
        }
        self.recover(state);
    }

    /// Power goes while the cache still holds writes. This is also a cut in the fence.
    fn power_cut(&mut self, state: &State) {
        let cached: Vec<usize> = (0..CELLS).filter(|i| state.cells[*i].cached != 0).collect();
        let homes = state.homes.iter().chain(&state.data);
        let homes = homes.map(|h| usize::from(h.cached != 0)).sum::<usize>();
        if cached.is_empty() && homes == 0 {
            return;
        }
        for choice in 0..3_u32.pow((cached.len() + homes) as u32) {
            let mut next = *state;
            let mut rest = choice;
            let mut how = || {
                let how = rest % 3;
                rest /= 3;
                how
            };
            for at in &cached {
                let cell = &mut next.cells[*at];
                let block = std::mem::take(&mut cell.cached);
                match how() {
                    0 => {}
                    1 => cell.persist(block),
                    _ => cell.persist(GARBAGE),
                }
            }
            for home in next.homes.iter_mut().chain(&mut next.data) {
                let value = std::mem::take(&mut home.cached);
                if value != 0 {
                    match how() {
                        0 => {}
                        1 => home.durable = value,
                        _ => home.durable = TORN,
                    }
                }
            }
            self.down(next, "power cut after a kernel crash");
        }
    }

    fn fault(&mut self, state: &State) {
        let tails = 0..self.tails();
        for at in tails.chain(TAILS..TAILS + usize::from(self.rules.ring)) {
            let cell = state.cells[at];
            // A cached block becomes durable first and can fail then.
            if cell.cached != 0 {
                continue;
            }
            for (block, step) in [
                (
                    GARBAGE,
                    if at < TAILS {
                        "garbage in a tail"
                    } else {
                        "garbage in the ring"
                    },
                ),
                (
                    cell.before,
                    if at < TAILS {
                        "lost tail"
                    } else {
                        "lost ring block"
                    },
                ),
            ] {
                if block == cell.durable {
                    continue;
                }
                let mut next = *state;
                next.cells[at].durable = block;
                next.faults += 1;
                next.may_fail = false;
                self.push(next, step);
            }
        }
    }

    fn recover(&mut self, state: &State) {
        self.found.recoveries += 1;
        let accepted = match self.verdict(state) {
            Verdict::Accept(accepted) => accepted,
            Verdict::Refuse(why) => {
                *self.found.refusals.entry(why).or_default() += 1;
                if state.faults == 0 {
                    self.found.false_refusals += 1;
                    self.violation("false refusal");
                }
                return;
            }
        };
        let Accepted { tail, list, .. } = &accepted;
        let mut next = *state;
        // The fence.
        for cell in &mut next.cells {
            if cell.cached != 0 {
                cell.persist(cell.cached);
            }
        }
        for home in next.homes.iter_mut().chain(&mut next.data) {
            if home.cached != 0 {
                home.durable = std::mem::take(&mut home.cached);
            }
        }
        if self.rules.heal {
            let mut writes = self.publication(*tail);
            writes.retain(|(place, block)| {
                matches!(place, Place::Cell(at) if next.cells[*at].durable != *block)
            });
            if !writes.is_empty() {
                self.found.repairs += 1;
                self.issue(&mut next, &writes, "cut in tail repair");
            }
        }
        let last = list.last().map_or(tail.c, |d| d.sequence);
        let mut k = tail.k;
        if last > tail.c {
            if tail.floor < last {
                k += 1;
                let floor = Tail {
                    k,
                    floor: last,
                    ..*tail
                };
                let writes = self.publication(floor);
                self.issue(&mut next, &writes, "cut in recovery floor");
            }
            // The images say what they write, not the history.
            let mut heard = *state;
            list.iter().for_each(|d| self.learn(&mut heard, *d));
            let writes = Self::homes(&heard, tail.c + 1..=last);
            self.issue(&mut next, &writes, "cut in recovery homes");
        }
        let used: u8 = list.iter().map(|d| 1 + d.images).sum();
        let end = Tail {
            k: k + 1,
            c: last,
            next: (tail.next + used) % self.rules.ring,
            chain: list.last().map_or(tail.chain, |d| d.id),
            epoch: tail.epoch + 1,
            floor: 0,
        };
        let writes = self.publication(end);
        self.issue(&mut next, &writes, "cut in final tail");
        if !self.judge(state, &next, &accepted, last) {
            return;
        }
        if tail.c > state.acknowledged {
            self.learn(&mut next, state.doubt);
        }
        for d in list {
            self.learn(&mut next, *d);
        }
        next.acknowledged = last;
        for at in usize::from(last) + 1..next.ids.len() {
            (next.ids[at], next.images[at], next.contents[at]) = (0, 0, 0);
            next.files[at] = 0;
        }
        next.proven = last;
        next.doubt = Descriptor::default();
        next.running = true;
        next.tail = end;
        next.may_fail = true;
        self.push(next, "recovered");
    }

    /// Hold a completed recovery against the history that the user knows.
    fn judge(&mut self, state: &State, after: &State, a: &Accepted, last: u8) -> bool {
        for d in &a.list {
            let known = state.ids[usize::from(d.sequence)];
            let own = match d.sequence <= state.acknowledged {
                true => known == d.id,
                false => d.sequence == state.acknowledged + 1 && state.doubt.id == d.id,
            };
            if !own {
                self.violation("a discarded transaction returns");
                return false;
            }
        }
        // What each home has to hold follows from the history up to `last`.
        let mut truth = *state;
        if a.tail.c > state.acknowledged {
            // An interrupted recovery has installed the attempt in doubt.
            let doubt = state.doubt;
            if (a.tail.c, a.tail.chain) != (doubt.sequence, doubt.id) {
                self.violation("a tail names an unknown transaction");
                return false;
            }
            self.learn(&mut truth, doubt);
        }
        a.list.iter().for_each(|d| self.learn(&mut truth, *d));
        let mut homes = [1; 2];
        for (place, s) in Self::homes(&truth, 2..=last) {
            if let Place::Home(i) = place {
                homes[i] = s as u8;
            }
        }
        if homes != after.homes.map(|h| h.durable) {
            self.violation("mixed homes");
            return false;
        }
        let file = truth.files[usize::from(last)];
        if file != 0 && after.data[usize::from(file >> 4) - 1].durable != file & 15 {
            self.violation("the file has other data");
            return false;
        }
        for d in &a.damaged {
            if d.sequence <= state.acknowledged {
                self.violation("acknowledged data is gone");
                return false;
            }
        }
        if last < state.acknowledged {
            if last < state.proven || last + 1 < state.acknowledged {
                self.violation("more than the newest transaction is lost");
                return false;
            }
            if state.faults == 0 {
                self.violation("a loss without a fault");
                return false;
            }
            match a.dropped_for_data {
                true => self.found.data_window += 1,
                false => self.found.window += 1,
            }
        }
        true
    }
}

fn rules(line: &str) -> Rules {
    let value = |name: &str, or: u8| {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(name)?.strip_prefix('=')?.parse().ok())
            .unwrap_or(or)
    };
    let word = |name: &str| line.split_whitespace().any(|w| w == name);
    let design = line.split_whitespace().next().unwrap();
    let out = Rules {
        gap: design.contains('G'),
        mirror: design.contains('M'),
        heal: design.contains('H'),
        data: word("data"),
        direct: word("direct"),
        hold: design.contains('F'),
        ring: value("ring", 6),
        commits: value("commits", 2),
        checkpoints: value("checkpoints", 1),
        crashes: value("crashes", 0),
        faults: value("faults", 1),
        kernel: !word("nokernel"),
        first: word("first"),
        late: word("late"),
    };
    assert!(out.ring <= 9 && out.ring >= 6 && (out.mirror || !out.heal));
    out
}

fn search(line: &str, traced: bool) -> Found {
    let found = Search::new(rules(line), traced).run();
    println!(
        "RESTART MODEL,{line},states={},recoveries={},repairs={},false refusals={},\
         refusals={:?},window={},data window={}",
        found.states,
        found.recoveries,
        found.repairs,
        found.false_refusals,
        found.refusals,
        found.window,
        found.data_window,
    );
    for (what, (count, trace)) in &found.violations {
        println!("VIOLATION,{line},{what},{count},{trace}");
    }
    found
}

#[test]
#[ignore = "reads its bounds from RESTART_MODEL"]
fn one() {
    let line = std::env::var("RESTART_MODEL").expect("RESTART_MODEL");
    search(&line, line.contains("trace"));
}

/// The rules that the format had before: no gap evidence and one block per
/// tail publication. One fault breaks all three promises.
#[test]
fn the_former_rules_fail() {
    let found = search("C crashes=2 commits=2 nokernel", true);
    let broken: Vec<_> = found.violations.keys().copied().collect();
    let more = "more than the newest transaction is lost";
    assert_eq!(broken, ["a discarded transaction returns", more]);
    assert_eq!(found.false_refusals, 0);
    // Mixed homes need an interrupted checkpoint.
    let found = search("C crashes=1 commits=3 checkpoints=2 nokernel", true);
    assert!(found.violations.contains_key("mixed homes"));
}

/// Mirrors and the tail repair do not replace gap evidence.
#[test]
fn gap_evidence_is_necessary() {
    let found = search("MH crashes=1 commits=2 checkpoints=0 nokernel", true);
    let broken: Vec<_> = found.violations.keys().copied().collect();
    assert_eq!(broken, ["more than the newest transaction is lost"]);
}

/// Without the repair, four crashes leave the current epoch in one block, and
/// the fault takes that block.
#[test]
fn the_tail_repair_is_necessary() {
    let found = search(
        "GM crashes=4 commits=2 checkpoints=0 nokernel first late",
        true,
    );
    let broken: Vec<_> = found.violations.keys().copied().collect();
    assert_eq!(broken, ["a discarded transaction returns"]);
}

fn holds(line: &str) {
    let found = search(line, false);
    assert!(found.violations.is_empty(), "{line}");
    assert_eq!(found.false_refusals, 0, "{line}");
    assert!(found.repairs > 0 && found.refusals["gap evidence"] > 0);
}

/// The same bounds as above with the repair.
#[test]
fn four_crashes_with_the_repair() {
    holds("GMH crashes=4 commits=2 checkpoints=0 nokernel late");
}

/// Gap evidence, mirrors and the repair hold in every search.
/// `doc/q6-q7-outcome.md` lists the larger runs.
#[test]
fn the_decided_rules_hold() {
    holds("GMH crashes=1 commits=3 checkpoints=2 ring=7");
    holds("GMH data crashes=1 commits=2 checkpoints=1");
}

/// The second fault needs a completed recovery after the first one.
#[test]
fn two_separated_faults() {
    holds("GMH faults=2 crashes=2 commits=2 checkpoints=0 nokernel");
}

/// Honest crashes alone never refuse and never lose an acknowledged commit.
#[test]
fn no_refusal_without_a_fault() {
    for line in [
        "GMH faults=0 commits=2 checkpoints=1",
        "GMH data faults=0 crashes=1 commits=2 checkpoints=1",
        "GMHF direct faults=0 crashes=2 commits=2 checkpoints=1",
        "GMHF direct data faults=0 crashes=2 commits=2 checkpoints=1",
    ] {
        let found = search(line, false);
        assert!(found.violations.is_empty() && found.refusals.is_empty());
        assert_eq!((found.window, found.false_refusals), (0, 0), "{line}");
    }
}

const OTHER: &str = "the file has other data";

/// Without the hold one cut and one fault are enough, in both commit orders: the
/// blocks that a lost transaction freed already have the data of the next one.
#[test]
fn the_hold_on_freed_blocks_is_necessary() {
    for order in ["", "data "] {
        let line = format!("GMH direct {order}crashes=1 commits=2 checkpoints=1");
        let found = search(&line, true);
        let broken: Vec<_> = found.violations.keys().copied().collect();
        assert_eq!(broken, [OTHER]);
        // Honest crashes alone do not show it.
        let found = search(&line.replace("crashes=1", "faults=0 crashes=2"), false);
        assert!(found.violations.is_empty());
    }
}

/// With it the same bounds hold, and larger ones.
#[test]
fn direct_data_with_the_hold() {
    holds("GMHF direct crashes=1 commits=2 checkpoints=1");
    holds("GMHF direct data crashes=1 commits=2 checkpoints=1");
    holds("GMHF direct crashes=1 commits=3 checkpoints=1 nokernel");
    holds("GMHF direct faults=2 crashes=2 commits=2 checkpoints=0 nokernel");
}
