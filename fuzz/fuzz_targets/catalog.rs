// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    CatalogError as Bad, RecoveryError, RecoveryLimits, RecoveryResource,
    journal::{Journal, fsck_with_limits, inspect_with_limits},
};
use astrafs_properties::{Bank, File, ID, ZERO, put, read_only, seal};
use astrafs_simulator::{Edge, Fault, Simulator};

libfuzzer_sys::fuzz_target!(|input: &[u8]| {
    let (&choice, fields) = input.split_first().unwrap_or((&0, &[]));
    let file = File::new(fields, b'f');
    let mut catalog = file.catalog(1);
    let map = 275 + file.name.len();
    // One known violation at a time. Preserve the checksum to exercise
    // semantic validation through both the home and pending decoder.
    let invalid = match choice % 10 {
        1 => {
            put(&mut catalog, 56, &[u64::MAX]);
            Some(Bad::Length)
        }
        2 => {
            catalog[275] = b'/';
            Some(Bad::Name)
        }
        3 => {
            put(&mut catalog, 258, &[3]);
            Some(Bad::Parent)
        }
        4 => {
            put(&mut catalog, 266, &[4]);
            Some(Bad::Reference)
        }
        5 => {
            put(&mut catalog, map + 8, &[1]);
            Some(Bad::Mapping)
        }
        6 => {
            put(&mut catalog, map + 24, &[6]);
            Some(Bad::Mapping)
        }
        7 => {
            put(&mut catalog, map + 40, &[7]);
            Some(Bad::PhysicalOverlap)
        }
        _ => None,
    };
    seal(&mut catalog);
    let mut limits = RecoveryLimits::default();
    let mut expected = invalid.map(RecoveryError::Catalog);
    if choice % 10 == 8 {
        limits.name_bytes = file.name.len();
        expected = Some(RecoveryError::LimitExceeded {
            resource: RecoveryResource::NameBytes,
            limit: file.name.len(),
            observed: file.name.len() + 1,
        });
    }
    let mut sim = Simulator::new(12).unwrap();
    let mut scratch = ZERO;
    let pending = choice & 0x80 != 0;
    if pending {
        // Eight format calls, two payloads, flush, descriptor, publish flush.
        sim.inject_at(12, Fault::PowerCut(Edge::After)).unwrap();
    }
    let mut journal = Journal::format(&mut sim, ID, 2, 1, &mut scratch).unwrap();
    assert_eq!(file.commit(&mut journal, &catalog).is_err(), pending);
    let image = sim.into_durable();
    let mut sim = Simulator::reopen(image.clone());
    let mut bank = Bank::default();
    let mut images = [ZERO; 2];
    assert_eq!(
        inspect_with_limits(&mut sim, &mut scratch, &mut images, bank.storage(), limits).err(),
        expected
    );
    read_only(&sim);
    let mut check = Simulator::reopen(image.clone());
    let result = fsck_with_limits(
        &mut check,
        &mut scratch,
        &mut images,
        bank.storage(),
        limits,
    );
    assert_eq!(result.err().map(|error| error.source), expected);
    assert_eq!(check.trace(), sim.trace());
    let mut sim = Simulator::reopen(image.clone());
    let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
    let result = journal.recover_with_limits(&mut scratch, &mut images, bank.storage(), limits);
    if let Some(error) = expected {
        assert_eq!(result.err(), Some(error));
        read_only(&sim);
        assert_eq!(sim.into_durable(), image);
    } else {
        file.verify(&result.unwrap(), &mut journal);
    }
});
