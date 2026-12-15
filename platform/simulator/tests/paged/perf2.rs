// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exercise the actual publisher and recovery path. No mock acknowledgements.
use super::*;
use astrafs_core::fs::{Access, group_commit::Overwrite};
use astrafs_core::journal::Phase;

const S: usize = 14;
type Volume<'d, 'a> = FileSystem<'d, 'a, Simulator, S>;
const OLD: Block = [0x7e; B];
const NEW: [Block; 4] = [[1; B], [2; B], [3; B], [4; B]];

#[derive(Clone, Copy, Debug)]
enum Case {
    Write(bool),
    Rename(bool),
    Group(usize),
}

fn base(p: &mut Pool) -> Image {
    p.images.resize(S, ZERO);
    let mut sim = Simulator::new(64).unwrap();
    {
        let mut handles = HandleTable::<2>::default();
        let mut fs = Volume::format_incremental(&mut sim, ID, p.storage(), &mut handles).unwrap();
        for name in [b"a", b"b"] {
            let h = fs.create(ROOT, name, ReadWrite).unwrap();
            fs.write_at(h, 0, &[0x7e; B * 2]).unwrap();
        }
        assert_eq!(fs.state(), JournalState::Clean { sequence: 5 });
    }
    sim.into_durable()
}

fn execute(
    sim: &mut Simulator,
    p: &mut Pool,
    case: Case,
    replay: bool,
    ack: &mut bool,
) -> Result<(), Error> {
    let mut handles = HandleTable::<2>::default();
    let mut fs = Volume::reopen(sim, p.storage(), &mut handles)?;
    if replay {
        return Ok(());
    }
    let a = fs.open(ROOT, b"a", ReadWrite)?;
    let b = fs.open(ROOT, b"b", ReadWrite)?;
    match case {
        Case::Write(sync) => {
            fs.write_at(a, 0, &NEW[0])?;
            if sync {
                fs.fsync(a)?;
            }
        }
        Case::Rename(sync) => {
            fs.rename(ROOT, b"a", ROOT, b"c")?;
            if sync {
                fs.sync()?;
            }
        }
        Case::Group(n) => {
            let batch = std::array::from_fn::<_, 4, _>(|i| Overwrite {
                handle: if i < 2 { a } else { b },
                offset: (i % 2 * B) as u64,
                data: &NEW[i],
            });
            let pending = fs.publish_overwrites(&batch[..n])?;
            assert_eq!(pending.sequence(), 6);
            *ack = true;
            pending.finish()?;
        }
    }
    *ack = true;
    Ok(())
}

// Old or new applies to the entire group, including across file handles.
// Start twice from just the durable bytes. The second open must be read-only.
fn verify_view(mut img: Image, p: &mut Pool, case: Case, new: bool) {
    let renamed = new && matches!(case, Case::Rename(_));
    let n = match case {
        Case::Group(n) => n,
        Case::Write(_) => 1,
        Case::Rename(_) => 0,
    };
    let mut offline = Simulator::reopen(img.clone());
    let report = journal::fsck(
        &mut offline,
        &mut p.scratch,
        &mut p.images,
        p.banks[0].storage(),
    )
    .unwrap();
    reads_only(&offline);
    assert_eq!(
        (
            report.accounting.files,
            report.accounting.entries,
            report.accounting.allocated_blocks
        ),
        (2, 2, 4)
    );
    for pass in 0..2 {
        let mut sim = Simulator::reopen(img);
        let mut handles = HandleTable::<2>::default();
        let mut fs = Volume::reopen(&mut sim, p.storage(), &mut handles).unwrap();
        assert_eq!(
            fs.state(),
            JournalState::Clean {
                sequence: 5 + u64::from(new)
            }
        );
        let (name, absent) = if renamed { (b"c", b"a") } else { (b"a", b"c") };
        assert!(matches!(
            fs.lookup(ROOT, absent),
            Err(FileError::Metadata(
                astrafs_core::MetadataError::EntryNotFound
            ))
        ));
        for (i, file) in [name, b"b"].into_iter().enumerate() {
            let h = fs.open(ROOT, file, ReadWrite).unwrap();
            for j in 0..2 {
                let mut buf = ZERO;
                assert_eq!(fs.read(h, &mut buf).unwrap(), B);
                let k = 2 * i + j;
                assert_eq!(buf, if new && k < n { NEW[k] } else { OLD });
            }
        }
        if pass == 1 {
            reads_only(&sim);
        }
        img = sim.into_durable();
    }
}

fn matrix(prefixes: bool) -> usize {
    let mut p = Pool::new();
    let seed = base(&mut p);
    let mut schedules = 0;
    for case in [
        Case::Write(true),
        Case::Write(false),
        Case::Rename(true),
        Case::Rename(false),
        Case::Group(1),
        Case::Group(2),
        Case::Group(3),
        Case::Group(4),
    ] {
        let mut good = Simulator::reopen(seed.clone());
        let mut ack = false;
        execute(&mut good, &mut p, case, false, &mut ack).unwrap();
        assert!(ack);
        let trace = good.trace().to_vec();
        let publish = trace.iter().position(|op| *op == Write(3)).unwrap() + 1;
        assert_eq!(trace[publish], Flush);
        // One live-reopen fence, four protocol flushes, optional caller sync.
        let explicit = matches!(case, Case::Write(true) | Case::Rename(true));
        assert_eq!(
            trace.iter().filter(|op| **op == Flush).count(),
            5 + usize::from(explicit)
        );
        verify_view(good.into_durable(), &mut p, case, true);
        let mut cut = Simulator::reopen(seed.clone());
        cut.inject_at(publish, Fault::PowerCut(Edge::After))
            .unwrap();
        execute(&mut cut, &mut p, case, false, &mut false).unwrap_err();
        let committed = cut.into_durable();
        let mut redo = Simulator::reopen(committed.clone());
        execute(&mut redo, &mut p, case, true, &mut false).unwrap();
        for (initial, ops, replay) in [
            (&seed, trace.as_slice(), false),
            (&committed, redo.trace(), true),
        ] {
            let mut pending = Vec::new();
            for (at, &op) in ops.iter().enumerate() {
                let mut faults = Vec::new();
                if !prefixes {
                    for edge in [Edge::Before, Edge::After] {
                        faults.extend([Fault::PowerCut(edge), Fault::Io(edge)]);
                    }
                }
                if let Write(home) = op {
                    pending.push(home);
                    if prefixes {
                        faults.extend((0..=B).map(Fault::Tear));
                    } else {
                        faults.extend(
                            [0, 1, 64, 511, 512, 2048, 4064, 4088, 4091, 4095, B].map(Fault::Tear),
                        );
                    }
                }
                for fault in faults {
                    let mut sim = Simulator::reopen(initial.clone());
                    sim.inject_at(at, fault).unwrap();
                    let mut ack = false;
                    let err = execute(&mut sim, &mut p, case, replay, &mut ack).unwrap_err();
                    let after =
                        matches!(fault, Fault::Io(Edge::After) | Fault::PowerCut(Edge::After));
                    let new = replay
                        || at > publish
                        || (at == publish && after)
                        || (at + 1 == publish && fault == Fault::Tear(B));
                    assert_eq!(
                        ack,
                        !replay && matches!(case, Case::Group(_)) && at > publish
                    );
                    if !replay && explicit && at + 1 == ops.len() {
                        assert!(matches!(
                            err,
                            FileError::Journal(JournalError::Io {
                                phase: Phase::Sync,
                                ..
                            })
                        ));
                    }
                    verify_view(sim.into_durable(), &mut p, case, new);
                    schedules += 1;
                }
                if op != Flush || prefixes {
                    continue;
                }
                // Include partial sector persistence, alternating sector masks,
                // full durability with a lost acknowledgement and empty fences.
                for mask in [0, 1, 0x55, 0xff] {
                    let sectors: Vec<_> = pending
                        .iter()
                        .enumerate()
                        .map(|(i, &b)| {
                            (
                                b,
                                if i % 2 == 1 && mask == 0x55 {
                                    0xaa
                                } else {
                                    mask
                                },
                            )
                        })
                        .collect();
                    let mut sim = Simulator::reopen(initial.clone());
                    sim.inject_flush_cut_at(at, &sectors).unwrap();
                    let mut ack = false;
                    execute(&mut sim, &mut p, case, replay, &mut ack).unwrap_err();
                    assert_eq!(
                        ack,
                        !replay && matches!(case, Case::Group(_)) && at > publish
                    );
                    verify_view(
                        sim.into_durable(),
                        &mut p,
                        case,
                        replay || at > publish || (at == publish && mask == 0xff),
                    );
                    schedules += 1;
                }
                pending.clear();
            }
        }
    }
    schedules
}

#[test]
fn perf2_commit_and_replay_edges_torn_blocks_and_interrupted_flushes() {
    let schedules = matrix(false);
    eprintln!("{schedules} edge, tear and interrupted flush schedules");
    assert_eq!(schedules, 2136);
}

#[test]
#[ignore = "full prefix sweep runs separately in release CI"]
fn perf2_every_write_prefix_including_replay() {
    // Distinct commit and replay write positions over the eight traces.
    let schedules = matrix(true);
    eprintln!("{schedules} prefix schedules");
    assert_eq!(schedules, 72 * (B + 1));
}

#[test]
fn perf2_abandoned_drain_requires_replay_and_blocks_log_reuse() {
    let mut p = Pool::new();
    let mut sim = Simulator::reopen(base(&mut p));
    let mut handles = HandleTable::<2>::default();
    let mut fs = Volume::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    let h = fs.open(ROOT, b"a", ReadWrite).unwrap();
    let op = Overwrite {
        handle: h,
        offset: 0,
        data: &NEW[0],
    };
    {
        let _published = fs.publish_overwrites(&[op]).unwrap();
    }
    assert!(matches!(
        fs.state(),
        JournalState::Committed { sequence: 6, .. }
    ));
    let mut out = ZERO;
    assert!(fs.read(h, &mut out).is_err());
    assert!(fs.publish_overwrites(&[op]).is_err());
    assert!(fs.write_at(h, 0, &OLD).is_err());
    assert!(fs.sync().is_err());
    verify_view(sim.into_durable(), &mut p, Case::Group(1), true);
}

#[test]
fn perf2_invalid_members_reject_the_entire_group_before_the_fence() {
    let mut p = Pool::new();
    let mut sim = Simulator::reopen(base(&mut p));
    let mut handles = HandleTable::<4>::default();
    let mut fs = Volume::reopen(&mut sim, p.storage(), &mut handles).unwrap();
    let h = fs.open(ROOT, b"a", ReadWrite).unwrap();
    let op = Overwrite {
        handle: h,
        offset: 0,
        data: &NEW[0],
    };
    let alias = fs.open(ROOT, b"a", ReadWrite).unwrap();
    let reader = fs.open(ROOT, b"b", Access::Read).unwrap();
    let stale = fs.open(ROOT, b"b", ReadWrite).unwrap();
    fs.close(stale).unwrap();
    assert!(fs.publish_overwrites(&[]).is_err());
    assert!(fs.publish_overwrites(&[op; 5]).is_err());
    for bad in [
        Overwrite { offset: 1, ..op },
        Overwrite {
            offset: 2 * B as u64,
            ..op
        },
        Overwrite {
            handle: alias,
            ..op
        },
        Overwrite {
            handle: reader,
            ..op
        },
        Overwrite {
            handle: stale,
            ..op
        },
    ] {
        assert!(fs.publish_overwrites(&[op, bad]).is_err());
    }
    reads_only(&sim);
    verify_view(sim.into_durable(), &mut p, Case::Group(4), false);
}

// Negative control only. This intentionally violates the flush contract
// at exactly one phase. Never provided by either actual device backend.
struct Omit {
    device: Simulator,
    phase: Phase,
    skipped: bool,
}
impl ReadBlocks for Omit {
    type Error = SimError;
    fn read(&mut self, n: u64, b: &mut Block) -> Result<(), SimError> {
        self.device.read(n, b)
    }
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.device.capacity()
    }
}
impl BlockDevice for Omit {
    fn write(&mut self, n: u64, b: &Block) -> Result<(), SimError> {
        if self.skipped {
            // Persist the next write ahead of the preceding volatile set.
            let prefix = if self.phase == Phase::Publish { 1 } else { B };
            self.device
                .inject_at(self.device.trace().len(), Fault::Tear(prefix))?;
        }
        self.device.write(n, b)
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.device.flush()
    }
    fn flush_for(&mut self, phase: Phase) -> Result<(), SimError> {
        if phase == self.phase {
            self.skipped = true;
            return Ok(());
        }
        self.flush()
    }
}

#[test]
fn perf2_no_journal_phase_can_simply_be_removed() {
    use astrafs_core::journal::RecordError;
    let mut p = Pool::new();
    let seed = base(&mut p);
    for phase in [
        Phase::Log,
        Phase::Publish,
        Phase::Install,
        Phase::Checkpoint,
    ] {
        let mut dev = Omit {
            device: Simulator::reopen(seed.clone()),
            phase,
            skipped: false,
        };
        let mut handles = HandleTable::<1>::default();
        let mut fs = FileSystem::<_, S>::reopen(&mut dev, p.storage(), &mut handles).unwrap();
        let h = fs.open(ROOT, b"a", ReadWrite).unwrap();
        let mut result = fs.write_at(h, 0, &NEW[0]);
        if phase == Phase::Checkpoint {
            // The apparent success would allow the next payload to replace
            // the only recoverable copy of the preceding transaction.
            assert_eq!(result, Ok(B));
            result = fs.write_at(h, 0, &NEW[1]);
        }
        assert!(matches!(
            result,
            Err(FileError::Journal(JournalError::Io {
                source: SimError::PowerLoss,
                ..
            }))
        ));
        assert!(dev.skipped);
        let mut sim = Simulator::reopen(dev.device.into_durable());
        if matches!(phase, Phase::Log | Phase::Checkpoint) {
            let failure = journal::inspect(
                &mut sim,
                &mut p.scratch,
                &mut p.images,
                p.banks[0].storage(),
            )
            .unwrap_err();
            assert!(matches!(
                failure,
                RecoveryError::Journal(JournalError::InvalidRecord(RecordError::PayloadChecksum {
                    slot: 0
                }))
            ));
            reads_only(&sim);
        } else {
            let mut handles = HandleTable::<1>::default();
            let mut fs = Volume::reopen(&mut sim, p.storage(), &mut handles).unwrap();
            let h = fs.open(ROOT, b"a", ReadWrite).unwrap();
            let mut got = ZERO;
            assert_eq!(fs.read(h, &mut got).unwrap(), B);
            let mut expected = OLD;
            if phase == Phase::Publish {
                assert_eq!(fs.state(), JournalState::Clean { sequence: 5 });
                expected[0] = NEW[0][0]; // mixed data despite an old checkpoint
            } else {
                assert_eq!(fs.state(), JournalState::Clean { sequence: 6 });
                // New checkpoint incorrectly certifies the old home bytes.
            }
            assert_eq!(got, expected);
        }
    }
}
