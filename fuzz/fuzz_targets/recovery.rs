// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    RecoveryError,
    journal::{Journal, JournalError, JournalState, inspect},
};
use astrafs_properties::{Bank, File, ID, ZERO, read_only};
use astrafs_simulator::{Edge, Fault, SimError, Simulator};

libfuzzer_sys::fuzz_target!(|input: &[u8]| {
    let (&choice, fields) = input.split_first().unwrap_or((&0, &[]));
    let old = File::new(&[], b'a');
    let new = File::new(fields, b'b');
    let mut sim = Simulator::new(12).unwrap();
    let mut scratch = ZERO;
    let mut journal = Journal::format(&mut sim, ID, 2, 1, &mut scratch).unwrap();
    assert_eq!(old.commit(&mut journal, &old.catalog(1)), Ok(1));

    // Payloads (2), flush, descriptor, publish flush, homes (2),
    // install flush, checkpoint, final flush.
    let call = usize::from(choice % 10);
    let edge = if choice & 0x80 == 0 {
        Edge::Before
    } else {
        Edge::After
    };
    let committed = call > 4 || (call == 4 && edge == Edge::After);
    let expected = if committed { &new } else { &old };
    let sequence = if committed { 2 } else { 1 };
    let mut sim = Simulator::reopen(sim.into_durable());
    // Reopening adds capacity, four control reads and one fence.
    sim.inject_at(6 + call, Fault::PowerCut(edge)).unwrap();
    let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
    assert!(matches!(
        new.commit(&mut journal, &new.catalog(2)),
        Err(JournalError::Io {
            source: SimError::PowerLoss,
            ..
        })
    ));
    assert_eq!(sim.trace().len(), 7 + call);

    let mut sim = Simulator::reopen(sim.into_durable());
    let mut images = [ZERO; 2];
    let mut bank = Bank::default();
    let report = inspect(&mut sim, &mut scratch, &mut images, bank.storage()).unwrap();
    read_only(&sim);
    let pending = committed && !(call == 9 && edge == Edge::After);
    let state = if pending {
        JournalState::Committed { sequence, count: 2 }
    } else {
        JournalState::Clean { sequence }
    };
    assert_eq!(report.state, state);

    // A second power loss during installation must preserve the same view.
    if pending && choice & 0x40 != 0 {
        let step = usize::from(fields.first().copied().unwrap_or(0) % 6);
        sim = Simulator::reopen(sim.into_durable());
        sim.inject_at(8 + step, Fault::PowerCut(edge)).unwrap();
        let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
        assert!(matches!(
            journal.recover(&mut scratch, &mut images, bank.storage()),
            Err(RecoveryError::Journal(JournalError::Io {
                source: SimError::PowerLoss,
                ..
            }))
        ));
        assert_eq!(sim.trace().len(), 9 + step);
    }
    for attempt in 0..2 {
        sim = Simulator::reopen(sim.into_durable());
        let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
        let recovered = journal
            .recover(&mut scratch, &mut images, bank.storage())
            .unwrap();
        expected.verify(&recovered, &mut journal);
        assert_eq!(journal.state(), JournalState::Clean { sequence });
        if attempt == 1 || !pending {
            read_only(&sim);
        }
    }
});
