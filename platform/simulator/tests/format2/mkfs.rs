// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! `mkfs` and the first writable open.

use crate::{
    fixture::{Op, Volume},
    rig::{
        MIN_GROUP, Memory, Recorder, commit, config, diagnose, formatted, mutations, peek, poke,
        reader, reopen, reseal, selected, session, store,
    },
};
use astrafs_core::{
    BlockDevice, ReadBlocks,
    format2::{
        Context, Field, Problem, Structure,
        header::{CopiesError, Damage, HeaderChoice, feature},
        journal::{
            recover::{RecoverError, recover},
            scan::Retention,
            tail::{TailSelection, Transition},
            writer::CommitOrder,
        },
        layout::TailSlot,
        mkfs::{Integrity, MkfsError, OpenError, format, initial_free, open, open_writable},
    },
};
use astrafs_simulator::{Edge, Fault, Operation, SimError, Simulator};

const R: Structure = Structure::InodeRecord;
const EXPERIMENT: Integrity = Integrity::Experimental { data_check: true };

/// Format, check every group against the independent fixture state, open
/// every group for the first time and check it again.
fn build(blocks: u64, groups: u32, journal: u32, integrity: Integrity) {
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = format(&mut sim, &config(blocks, groups, journal, integrity)).unwrap();
    let writes = |t: &[Operation]| {
        t.iter()
            .filter(|o| matches!(o, Operation::Write(_)))
            .count()
    };
    let flushes = |t: &[Operation]| t.iter().filter(|o| **o == Operation::Flush).count();
    assert_eq!(flushes(sim.trace()), 2);
    let mut count = 2;
    let mut sizes = Vec::new();
    for id in 1..=groups {
        let g = Context::new(&decoded, id).unwrap().group;
        sizes.push(g.size());
        count += u64::from(journal) + g.bitmap_blocks() + g.summary_blocks() + 2;
    }
    assert_eq!(writes(sim.trace()) as u64, count);
    assert_eq!(sizes.iter().sum::<u64>(), blocks - 2);
    assert!(sizes.iter().max().unwrap() - sizes.iter().min().unwrap() <= 1);

    let mut image = sim.into_durable();
    let choice = open_writable(&mut Simulator::reopen(image.clone())).unwrap();
    assert_eq!(choice, HeaderChoice::Both(decoded));
    for id in 1..=groups {
        let ctx = Context::new(choice.decoded(), id).unwrap();
        let volume = Volume::formatted(ctx, CommitOrder::TwoFlush);
        volume.check(&mut reader(&image), &[]).unwrap();
        assert_eq!(volume.free(), initial_free(&ctx.group));
        assert!(
            (ctx.group.start() + 1..ctx.group.bitmap_start())
                .filter(|&b| TailSlot::B
                    .copies()
                    .iter()
                    .all(|s| ctx.group.tail_address(*s) != b))
                .all(|b| peek(&image, b) == [0; 4096])
        );

        // First open: nothing to accept, a fence and the final tail in A.
        let (recovery, next, _) = reopen(&image, &ctx).unwrap();
        assert!(matches!(
            recovery.classification.tails.selection,
            TailSelection::Sole { .. }
        ));
        let r = recovery.classification.reads;
        assert_eq!((r.tails, r.ring, r.data), (4, ctx.group.ring_len(), 0));
        assert_eq!((recovery.traffic.writes, recovery.traffic.flushes), (2, 2));
        let tail = selected(&next, &ctx);
        assert_eq!(tail.next, ctx.group.ring_start());
        assert_eq!(
            (
                tail.k, tail.c, tail.chain, tail.epoch, tail.floor, tail.flags
            ),
            (2, 1, 0, 1, 0, 0)
        );
        assert!(matches!(
            crate::rig::tails(&next, &ctx).selection,
            TailSelection::Pair {
                transition: Transition::RecoveryWithoutInstallation,
                ..
            }
        ));
        volume.check(&mut reader(&next), &[]).unwrap();
        image = next;
    }
}

#[test]
fn minimum_uneven_and_large_groups() {
    build(2 + MIN_GROUP, 1, 512, Integrity::Off);
    build(2 + MIN_GROUP, 1, 512, EXPERIMENT);
    build(
        2 + MIN_GROUP,
        1,
        512,
        Integrity::Experimental { data_check: false },
    );
    // Three groups with a remainder of two.
    build(2 + 3 * 700 + 2, 3, 512, Integrity::Off);
    // Two bitmap blocks, the second nearly all past the end.
    build(2 + 32_224 + 5, 1, 1024, EXPERIMENT);
    // The volume ring limit exactly: J * N = 65,536.
    build(2 + 64 * 1200 + 63, 64, 1024, Integrity::Off);
}

#[test]
fn two_summary_blocks() {
    // 1,008 bitmap blocks need a second summary block with one entry.
    build(2 + 1007 * 32_224 + 100, 1, 512, Integrity::Off);
}

#[test]
fn bad_configurations_issue_no_io() {
    let cases = [
        (2 + MIN_GROUP - 1, 1, 512, Field::BlockCount),
        (2 + 3 * MIN_GROUP - 1, 3, 512, Field::BlockCount),
        (1 << 20, 0, 512, Field::GroupCount),
        (1 << 20, 65, 512, Field::GroupCount),
        (1 << 20, 1, 511, Field::JournalBlocks),
        (1 << 24, 64, 1025, Field::JournalBlocks),
        (1 << 24, 2, 65_536, Field::JournalBlocks),
    ];
    for (blocks, groups, journal, field) in cases {
        let mut sim = Simulator::new(blocks).unwrap();
        match format(&mut sim, &config(blocks, groups, journal, Integrity::Off)) {
            Err(MkfsError::Config(e)) => assert_eq!(e.field, field, "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(sim.trace().is_empty());
        // The failed attempt did not spend the fresh image.
        assert!(astrafs_core::FreshImage::claim_fresh(&mut sim).unwrap());
    }
    let ok = config(2 + MIN_GROUP, 1, 512, Integrity::Off);
    // The caller's root times, on the smallest volume.
    for nanoseconds in [1_000_000_000, u32::MAX] {
        let mut bad = ok;
        bad.time.nanoseconds = nanoseconds;
        let mut sim = Simulator::new(ok.blocks).unwrap();
        match format(&mut sim, &bad) {
            Err(MkfsError::Config(e)) => {
                assert_eq!((e.structure, e.field), (R, Field::Nanoseconds));
                let problem = Problem::Range {
                    min: 0,
                    max: 999_999_999,
                    actual: nanoseconds.into(),
                };
                assert_eq!(e.problem, problem);
            }
            other => panic!("{other:?}"),
        }
        assert!(sim.trace().is_empty());
        // The same device still formats, with the largest valid value.
        bad.time.nanoseconds = 999_999_999;
        format(&mut sim, &bad).unwrap();
    }
    let mut small = Simulator::new(MIN_GROUP).unwrap();
    assert!(matches!(
        format(&mut small, &ok),
        Err(MkfsError::DeviceTooSmall { .. })
    ));
    let mut used = Simulator::new(2 + MIN_GROUP).unwrap();
    format(&mut used, &ok).unwrap();
    assert_eq!(format(&mut used, &ok), Err(MkfsError::NotFresh));
    assert_eq!(mutations(small.trace()), 0);
}

/// The header is judged before any journal block is read.
#[test]
fn open_refuses_before_journal_io() {
    let blocks = 2 + 64 * 1200;
    let mut sim = Simulator::new(blocks).unwrap();
    format(&mut sim, &config(blocks, 64, 1024, Integrity::Off)).unwrap();
    let image = sim.into_durable();
    let change = |at: usize, value: u32| {
        let mut out = image.clone();
        for copy in 0..2 {
            out = poke(&out, copy, |b| {
                b[at..at + 4].copy_from_slice(&value.to_le_bytes());
                crate::rig::reseal(b);
            });
        }
        out
    };
    let refuse = |image| {
        let mut sim = Simulator::reopen(image);
        let error = open(&mut sim).unwrap_err();
        assert_eq!(
            sim.trace(),
            [Operation::Capacity, Operation::Read(0), Operation::Read(1)]
        );
        match error {
            OpenError::Header(CopiesError::Invalid(e)) => e,
            other => panic!("{other:?}"),
        }
    };
    let ring = refuse(change(84, 1025));
    assert_eq!(ring.field, Field::JournalBlocks);
    let text = ring.to_string();
    assert!(text.contains("1025") && text.contains("64"), "{text}");
    // DATA_CHECK and hybrid's NOCOW without INTEGRITY.
    for bits in [feature::DATA_CHECK, feature::NOCOW] {
        assert_eq!(
            refuse(change(64, bits as u32)).field,
            Field::IncompatFeatures
        );
    }

    // An unsupported read-only feature refuses a writable open only.
    let quota = change(56, 1);
    assert!(open(&mut Simulator::reopen(quota.clone())).is_ok());
    assert_eq!(
        open_writable(&mut Simulator::reopen(quota)),
        Err(OpenError::ReadOnly { unsupported: 1 })
    );
    read_only_features_refuse_recovery();
    // One damaged copy is reported and not repaired.
    let torn = poke(&image, 0, |b| b[200] ^= 1);
    assert!(matches!(
        open(&mut Simulator::reopen(torn)),
        Ok(HeaderChoice::Degraded {
            copy: 1,
            other: Damage::BadChecksum,
            ..
        })
    ));
    // The volume must fit the device.
    let mut short = Simulator::new(blocks - 1).unwrap();
    for b in 0..2 {
        short.write(b, &peek(&image, b)).unwrap();
    }
    assert!(matches!(open(&mut short), Err(OpenError::Geometry(_))));
}

/// `open` serves inspection, so it accepts these volumes and a group context
/// follows. The public recovery must refuse them itself, before any I/O.
fn read_only_features_refuse_recovery() {
    let (empty, ctx, mut v) = formatted(CommitOrder::TwoFlush, 64);
    let txn = v.apply(&[Op::Create("a")]);
    let ((), live) = session(&empty, &ctx, |w, sim| {
        commit(w, sim, &txn).unwrap();
    });
    for (image, transactions) in [(&empty, 0), (&live, 1)] {
        for bit in [None, Some(0), Some(63)] {
            let mask = bit.map_or(0, |b| 1u64 << b);
            let mut sealed = image.clone();
            for copy in 0..2 {
                sealed = poke(&sealed, copy, |b| {
                    b[56..64].copy_from_slice(&mask.to_le_bytes());
                    reseal(b);
                });
            }
            let mut sim = Simulator::reopen(sealed.clone());
            let choice = open(&mut sim).unwrap();
            let ctx = Context::new(choice.decoded(), 1).unwrap();
            // Diagnostics work on the same bytes.
            for retention in [Retention::Retain, Retention::Release] {
                let (c, _) = diagnose(&sealed, &ctx, retention).unwrap();
                assert_eq!(c.transactions, transactions);
            }
            let from = sim.trace().len();
            let result = recover(&mut sim, &ctx, &mut Memory::new(&ctx).storage());
            let after = &sim.trace()[from..];
            if bit.is_none() {
                assert_eq!(result.unwrap().classification.transactions, transactions);
                continue;
            }
            assert_eq!(result, Err(RecoverError::ReadOnly { unsupported: mask }));
            assert!(after.is_empty());
            assert!(sim.into_durable() == sealed);
        }
    }
}

/// A format stops at the first error. No cut before the header barrier
/// leaves a volume, and any header that survives finds complete groups.
#[test]
fn interrupted_format() {
    let blocks = 2 + MIN_GROUP;
    let config = config(blocks, 1, 512, EXPERIMENT);
    let mut clean = Recorder::new(Simulator::new(blocks).unwrap());
    let decoded = format(&mut clean, &config).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    let volume = Volume::formatted(ctx, CommitOrder::DataCheck);
    let trace = clean.sim.trace().to_vec();
    let flushes: Vec<_> = (0..trace.len())
        .filter(|&i| trace[i] == Operation::Flush)
        .collect();
    let end = flushes[1];
    let mut opened = 0;
    for at in (1..=end)
        .step_by(37)
        .chain([flushes[0], end - 2, end - 1, end])
    {
        for fault in [
            Fault::Io(Edge::Before),
            Fault::Io(Edge::After),
            Fault::PowerCut(Edge::Before),
            Fault::PowerCut(Edge::After),
            Fault::Halt(Edge::After),
        ] {
            let mut sim = Simulator::new(blocks).unwrap();
            sim.inject_at(at, fault).unwrap();
            assert!(matches!(
                format(&mut sim, &config),
                Err(MkfsError::Device(_))
            ));
            assert_eq!(sim.trace().len(), at + 1);
            let image = sim.into_durable();
            match open(&mut Simulator::reopen(image.clone())) {
                Ok(_) => {
                    opened += 1;
                    assert_eq!(at, end);
                    volume.check(&mut reader(&image), &[]).unwrap();
                }
                Err(e) => assert!(matches!(e, OpenError::Header(CopiesError::NoValidCopy(_)))),
            }
        }
    }
    assert_eq!(opened, 3);
    // Every sector subset of the two header copies.
    let body = clean_body(&clean);
    let headers = [0, 1].map(|copy| peek_live(&mut clean, copy));
    for masks in 0..=u16::MAX {
        if masks.count_ones() > 2 && masks.count_ones() < 14 && masks % 97 != 0 {
            continue;
        }
        let [a, b] = masks.to_le_bytes();
        let mut sim = Simulator::reopen(body.clone());
        for (copy, bytes) in (0..).zip(&headers) {
            sim.write(copy, bytes).unwrap();
        }
        sim.inject_flush_cut_at(2, &[(0, a), (1, b)]).unwrap();
        assert_eq!(sim.flush(), Err(SimError::PowerLoss));
        let image = sim.into_durable();
        if let Ok(choice) = open(&mut Simulator::reopen(image)) {
            assert_eq!(*choice.decoded(), decoded);
        }
    }
}

fn peek_live(recorder: &mut Recorder, block: u64) -> astrafs_core::Block {
    let mut out = [0; 4096];
    recorder.sim.read(block, &mut out).unwrap();
    out
}

/// The formatted groups without either header copy.
fn clean_body(recorder: &Recorder) -> astrafs_simulator::Image {
    let blocks: Vec<_> = recorder
        .log
        .iter()
        .filter_map(|e| match e {
            crate::rig::Event::Write(b, bytes) if *b > 1 => Some((*b, **bytes)),
            _ => None,
        })
        .collect();
    store(
        &Simulator::new(2 + MIN_GROUP).unwrap().into_durable(),
        &blocks,
    )
}

#[test]
fn read_back_catches_a_misdirected_format_write() {
    let blocks = 2 + MIN_GROUP;
    let mut sim = Simulator::new(blocks).unwrap();
    // Trace index 1 writes the anchor. Send it past the written area.
    sim.inject_at(1, Fault::Misdirect(blocks - 1)).unwrap();
    let error = format(&mut sim, &config(blocks, 1, 512, Integrity::Off)).unwrap_err();
    assert_eq!(error, MkfsError::Verify { block: 2 });
}
