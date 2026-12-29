// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Two readers of file data that are easily confused. The scan of the journal verifies what
//! pending one-flush transactions wrote, in every check. The scrub compares each mapped block
//! with its digest, and only on request. The reads show which of them has seen a block.

use crate::{
    bench::{DATA_CHECK, DIGESTS, Mode, PLAIN, clean, with},
    model::{BLOCK, FileOp},
    rig::poke,
    world::check::{Desk, Findings},
};
use astrafs_core::format2::{
    fsck::{self, Code, Contents, Detail, Options, Report, Status},
    mkfs,
};
use astrafs_simulator::{Image, Operation, Simulator};

/// Blocks of the file, the changed one among them, and one that the successor writes.
const FILE: u64 = 9;
const CHANGED: u64 = 4;
const NEXT: u64 = 7;

/// What the pending part of the journal is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Journal {
    /// The transaction with the block, and nothing after it.
    Newest,
    /// A valid one follows and leaves the block alone.
    Followed,
    /// Both are at their homes.
    Checkpointed,
}

struct Sample {
    image: Image,
    /// The changed block of inode 2.
    bad: u64,
}

fn write(at: u64, blocks: u64, byte: u8) -> FileOp {
    FileOp::Write(at * BLOCK, vec![byte; (blocks * BLOCK) as usize])
}

fn sample(mode: Mode, journal: Journal) -> Sample {
    let (image, ctx) = clean(300, mode, 1);
    let (bad, image) = with(&image, &ctx, mode, |b| {
        b.run(2, &write(0, FILE, 1)).unwrap();
        b.w.checkpoint();
        b.run(2, &write(CHANGED, 1, 2)).unwrap();
        if journal != Journal::Newest {
            b.run(2, &write(NEXT, 1, 3)).unwrap();
        }
        if journal == Journal::Checkpointed {
            b.w.checkpoint();
        }
        b.w.state().files[&2].cells[&CHANGED].physical
    });
    let image = poke(&image, bad, |b| b[100] ^= 1);
    Sample { image, bad }
}

struct Run {
    report: Report,
    found: Findings,
    /// Reads of the damaged block, and of any file block.
    bad: usize,
    data: usize,
}

fn run(sample: &Sample, data: bool) -> Run {
    let mut sim = Simulator::reopen(sample.image.clone());
    let choice = mkfs::open(&mut sim).unwrap();
    let from = sim.trace().len();
    let mut desk = Desk::new(&choice);
    let mut found = Findings::default();
    let options = Options {
        data,
        ..Options::default()
    };
    let report = fsck::check(&mut sim, &choice, &mut desk.memory(), options, &mut found).unwrap();
    let trace = &sim.trace()[from..];
    assert!(trace.iter().all(|o| matches!(o, Operation::Read(_))));
    let count = |f: &dyn Fn(u64) -> bool| {
        let hit = |o: &&Operation| matches!(o, Operation::Read(b) if f(*b));
        trace.iter().filter(hit).count()
    };
    let group = found.groups[0].group;
    let is_data =
        |b: u64| group.is_dynamic(b) && !sample.image.block(b).unwrap().starts_with(b"AFS2");
    Run {
        report,
        bad: count(&|b| b == sample.bad),
        data: count(&is_data),
        found,
    }
}

impl Run {
    /// Findings of the journal and of the scrub, each with the right place. The advisory free
    /// count is only a note.
    fn findings(&self, bad: u64) -> (u64, u64) {
        for f in self.found.all.iter().filter(|f| f.code != Code::FreeCount) {
            let logical = match f.detail {
                Detail::Data(d) if f.code == Code::JournalData => d.logical,
                Detail::Digest { logical, .. } if f.code == Code::Digest => logical,
                _ => panic!("{f:?}"),
            };
            assert_eq!((f.block, f.inode, logical), (Some(bad), Some(2), CHANGED));
        }
        let of = |code| self.report.counts.of(code);
        (of(Code::JournalData), of(Code::Digest))
    }

    fn contents(&self) -> (Contents, u64) {
        assert_eq!(self.report.written, FILE);
        (self.report.contents, self.report.digests)
    }
}

const QUIET: (Contents, u64) = (Contents::NotRequested, 0);
const WHOLE: (Contents, u64) = (Contents::Complete, FILE);

/// The damaged block is still mapped and a later transaction is valid. So recovery keeps
/// both, and the ordinary check already knows, although it was not asked to scrub.
#[test]
fn a_check_sees_pending_damage_without_a_scrub() {
    let sample = sample(DATA_CHECK, Journal::Followed);
    let quiet = run(&sample, false);
    assert_eq!(quiet.contents(), QUIET);
    assert_eq!(quiet.findings(sample.bad), (1, 0));
    assert_eq!(quiet.report.status(), Status::Corrupt);
    // One block of each transaction, by the scan.
    assert_eq!((quiet.bad, quiet.data), (1, 2));

    let whole = run(&sample, true);
    assert_eq!(whole.contents(), WHOLE);
    assert_eq!(whole.findings(sample.bad), (1, 1));
    assert_eq!(whole.report.status(), Status::Corrupt);
    assert_eq!((whole.bad, whole.data), (2, 2 + FILE as usize));
}

/// The same block in the newest transaction, which no floor covers. Recovery would discard
/// it, so it is no damage of the file, and the scrub compares the block before it.
#[test]
fn a_check_sees_the_discard_without_a_scrub() {
    let sample = sample(DATA_CHECK, Journal::Newest);
    for (data, contents, reads) in [(false, QUIET, 1), (true, WHOLE, 1 + FILE as usize)] {
        let run = run(&sample, data);
        assert_eq!(run.contents(), contents);
        assert_eq!(run.findings(sample.bad), (0, 0));
        assert!(run.found.groups[0].discarded.is_some());
        assert_eq!(run.report.status(), Status::ReplayRequired);
        // Only the scan reads the damaged block.
        assert_eq!((run.bad, run.data), (1, reads));
    }
}

/// The controls. After a checkpoint only the scrub can know, in the other order too, and
/// also for pending transactions there. Without digests nobody can, and no block is read.
#[test]
fn only_the_scrub_sees_damage_at_rest() {
    for (mode, journal) in [
        (DATA_CHECK, Journal::Checkpointed),
        (DIGESTS, Journal::Checkpointed),
        (DIGESTS, Journal::Newest),
        (DIGESTS, Journal::Followed),
        (PLAIN, Journal::Checkpointed),
        (PLAIN, Journal::Newest),
        (PLAIN, Journal::Followed),
    ] {
        let sample = sample(mode, journal);
        let quiet = run(&sample, false);
        assert_eq!(quiet.contents(), QUIET, "{mode:?} {journal:?}");
        assert_eq!(quiet.findings(sample.bad), (0, 0));
        assert_eq!((quiet.bad, quiet.data), (0, 0));
        let sound = match journal {
            Journal::Checkpointed => Status::Clean,
            _ => Status::ReplayRequired,
        };
        assert_eq!(quiet.report.status(), sound);

        let whole = run(&sample, true);
        if mode == PLAIN {
            assert_eq!(whole.contents(), (Contents::NoDigests, 0));
            assert_eq!(whole.findings(sample.bad), (0, 0));
            assert_eq!((whole.bad, whole.data), (0, 0));
            assert_eq!(whole.report.status(), sound);
        } else {
            assert_eq!(whole.contents(), WHOLE);
            assert_eq!(whole.findings(sample.bad), (0, 1));
            assert_eq!((whole.bad, whole.data), (1, FILE as usize));
            assert_eq!(whole.report.status(), Status::Corrupt);
        }
    }
}
