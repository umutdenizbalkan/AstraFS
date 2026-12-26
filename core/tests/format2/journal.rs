// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Journal v5: the epoch and install-floor vectors, every listed pair
//! outcome, a reachable history from format, successor classification,
//! descriptor bodies, image sets and data-check blocks.
//!
//! The vectors are isolated arithmetic: several pairs are not reachable
//! histories. `reachable_history_from_format` follows the format's table.
//! Replay order, fallback, installation and the decision table are META2b.

use super::blocks::{data_check_transaction, inode_block, mixed_records};
use super::fixtures::{self, C2_A, descriptor_at, metadata, tail};
use super::support::*;
use astrafs_core::{
    Block,
    format2::{
        Error, Field, Problem, Structure,
        anchor::Anchor,
        envelope::{Generation, Magic},
        journal::{
            descriptor::{
                self, DataBudget, Descriptor, End, Entry, Expected, Header, Kind, Refusal,
                Successor,
            },
            image::{self, DataBlock, ImageError},
            tail::{
                self, CheckedTail, PairError, SlotState, Tail, TailSelection, Tails as Slots,
                Transition,
            },
        },
        layout::TailSlot,
        mapping::{ExtentLeaf, Item, ItemSpec, State},
    },
};

const C2_SUCCESSOR: u32 = 0xa0ee_e6eb;

struct Tails {
    existing: Block,
    floor: Block,
    checkpoint: Block,
    recovery: Block,
    discard: Block,
    floor_epoch_1: Block,
    checkpoint_below_floor: Block,
    floor_equal_c: Block,
    floor_past_bound: Block,
    floor_mirror: Block,
    checkpoint_mirror: Block,
    successor_epoch_1: Block,
}

fn with_floor(floor: u64) -> Block {
    // The encoder refuses these floors, so the bytes are built here.
    let mut block = tail(3, 5, 7, C2_A, 0, 6);
    put64(&mut block, 96, floor);
    reseal(&mut block);
    block
}

/// The copy of a tail at another block.
fn mirror(primary: &Block, address: u64) -> Block {
    let mut block = *primary;
    put64(&mut block, 8, address);
    reseal(&mut block);
    block
}

fn tails() -> Tails {
    Tails {
        existing: tail(2, 5, 7, C2_A, 0, 0),
        floor: tail(3, 5, 7, C2_A, 0, 6),
        checkpoint: tail(4, 6, 9, C2_SUCCESSOR, 0, 0),
        recovery: tail(4, 6, 9, C2_SUCCESSOR, 1, 0),
        discard: tail(3, 5, 7, C2_A, 1, 0),
        floor_epoch_1: tail(3, 5, 7, C2_A, 1, 6),
        checkpoint_below_floor: tail(4, 5, 7, C2_A, 0, 0),
        floor_equal_c: with_floor(5),
        floor_past_bound: with_floor(516),
        floor_mirror: mirror(&tail(3, 5, 7, C2_A, 0, 6), 1026),
        checkpoint_mirror: mirror(&tail(4, 6, 9, C2_SUCCESSOR, 0, 0), 1025),
        successor_epoch_1: descriptor_at(7, 6, C2_A, 1, &[metadata(1030, 0xa035_8960)]),
    }
}

#[test]
fn epoch_and_floor_vectors() {
    let t = tails();
    for (name, block, c2, hash) in [
        (
            "floor",
            &t.floor,
            0x3df7_2684,
            "6b4238f6cb6b4cf4047badb6bce662664956deb8dec4a12268c81dff73c4f025",
        ),
        (
            "checkpoint",
            &t.checkpoint,
            0xa256_99c7,
            "e9f23ca30f0231f08872578f87831c66ddb0e840fd6eaa3aed704a21cddefd7a",
        ),
        (
            "recovery",
            &t.recovery,
            0xeaf6_cc4d,
            "d89b5072a7db28792e8997605c1ee47eafabb5adaca41764d4c7c71e989609d0",
        ),
        (
            "discard",
            &t.discard,
            0x48b4_671a,
            "2d8c17191a42c7b4f043276d54bfbc0420505ad859b02d421b2e1c1ef7a106e8",
        ),
        (
            "successor_epoch_1",
            &t.successor_epoch_1,
            0xc709_83e7,
            "0bacd62c42972a2c1d89169f3b15aa5d926155a0526983819861b16d9074a0b4",
        ),
        (
            "floor_epoch_1",
            &t.floor_epoch_1,
            0x7557_730e,
            "2094566a447bd0aac9e79be34f72b0fe40b7765d9388754adfbf044a2ec26815",
        ),
        (
            "checkpoint_below_floor",
            &t.checkpoint_below_floor,
            0xd0d4_d664,
            "0a0d916c684885b6ce2ebdc6de7bd51bc100192e5935845411aef5b707460a06",
        ),
        (
            "floor_equal_c",
            &t.floor_equal_c,
            0x2306_ac8e,
            "5e3654437ab69be4fc4c585df2362abe649af0220cc612007d8230a00fa89dbb",
        ),
        (
            "floor_past_bound",
            &t.floor_past_bound,
            0xc12c_925c,
            "af63bc873f66c78c02c9fe09ee38781ec20da1c0e18c44687fa7ba13e72652d3",
        ),
        (
            "floor_mirror",
            &t.floor_mirror,
            0x18f0_e2a9,
            "9b659bdd848c7a2763eaf5ce14ffca8a28060008cc3a8def7150505ac01d0a3e",
        ),
        (
            "checkpoint_mirror",
            &t.checkpoint_mirror,
            0xb3ae_2284,
            "465f83a9d829ef9371f0a61fa89ed7811c11c3ea3468fd96707806bf8b71b942",
        ),
        (
            "existing",
            &t.existing,
            0xdd4a_2a23,
            "803d761956e0d5ab0231c494638dde2c3ebf9fb50ce73f966671499949627052",
        ),
    ] {
        assert_eq!(stored(block), c2, "{name}");
        assert_eq!(sha256(block), hash, "{name}");
        assert_eq!(crc(block), 0x4867_4bc7, "{name}");
    }
    let rows = |block: &Block| block[64..112].to_vec();
    #[rustfmt::skip]
    let floor = [3, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0,
                 0x87, 0xd5, 0x4e, 0x5c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    #[rustfmt::skip]
    let recovery = [4, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0,
                    0xeb, 0xe6, 0xee, 0xa0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    #[rustfmt::skip]
    let discard = [3, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0,
                   0x87, 0xd5, 0x4e, 0x5c, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
                   0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(rows(&t.floor), floor);
    assert_eq!(rows(&t.recovery), recovery);
    assert_eq!(rows(&t.discard), discard);
    assert_eq!(
        &t.successor_epoch_1[64..80],
        &[0x87, 0xd5, 0x4e, 0x5c, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]
    );
    // Slot A is block 3 for even k, slot B block 4 for odd k.
    assert_eq!(
        (t.existing[8], t.floor[8], t.checkpoint[8], t.discard[8]),
        (3, 4, 3, 4)
    );

    for (name, block) in [
        ("tail", t.existing),
        ("tail_floor", t.floor),
        ("tail_checkpoint", t.checkpoint),
        ("tail_recovery", t.recovery),
        ("tail_discard", t.discard),
        ("tail_floor_epoch_1", t.floor_epoch_1),
        ("tail_checkpoint_below_floor", t.checkpoint_below_floor),
        ("tail_floor_equal_c", t.floor_equal_c),
        ("tail_floor_past_bound", t.floor_past_bound),
        ("tail_floor_mirror", t.floor_mirror),
        ("tail_checkpoint_mirror", t.checkpoint_mirror),
        ("successor_epoch_1", t.successor_epoch_1),
    ] {
        dump(name, &block);
    }
    let f = fixtures::fixtures();
    for (name, block) in [
        ("bitmap_a", f.bitmap_a),
        ("bitmap_b", f.bitmap_b),
        ("descriptor_a", f.descriptor_a),
        ("descriptor_b", f.descriptor_b),
        ("leaf_a", f.leaf_a),
        ("leaf_b", f.leaf_b),
        ("successor", f.successor),
        ("first_after_format", f.first_after_format),
        ("bitmap_a_gen2", f.bitmap_a2),
        ("first_after_format_valid", f.valid_pair),
        ("full_leaf", f.full_leaf),
        ("internal_node", f.internal_node),
        ("data", f.data),
        (
            "n9_successor",
            descriptor_at(7, 6, fixtures::C2_B, 0, &[metadata(1030, 0xa035_8960)]),
        ),
    ] {
        dump(name, &block);
    }
}

pub fn decoded(block: &Block, slot: TailSlot) -> CheckedTail {
    Tail::decode(block, slot, &ctx()).unwrap()
}

/// Only the encoder and decoder together give a checked tail.
pub fn checked(tail: &Tail) -> CheckedTail {
    let mut out = [0; 4096];
    tail.encode(&ctx(), &mut out).unwrap();
    decoded(&out, tail.slot())
}

pub fn tail_error(address: u64, field: Field, problem: Problem) -> Error {
    Error {
        structure: Structure::Tail,
        address: Some(address),
        index: None,
        field,
        problem,
    }
}

pub fn pair_error(attempted: Transition, field: Field, problem: Problem) -> PairError {
    PairError {
        attempted,
        error: Error {
            structure: Structure::TailPair,
            address: None,
            index: None,
            field,
            problem,
        },
    }
}

/// Select from the primary blocks alone, with both mirrors blank.
pub fn select_tail(
    a: &Block,
    b: &Block,
    c: &astrafs_core::format2::envelope::Context,
) -> TailSelection {
    let state = |block, slot| tail::classify_slot(block, slot, c);
    let states = [state(a, TailSlot::A), state(b, TailSlot::B)];
    Slots::select([states[0], states[1], SlotState::Blank, SlotState::Blank]).selection
}

/// Place the two blocks in their own slots and select.
fn select(x: &Block, y: &Block) -> TailSelection {
    let (a, b) = if x[8] == 3 { (x, y) } else { (y, x) };
    select_tail(a, b, &ctx())
}

#[test]
fn every_listed_pair_outcome() {
    use TailSlot::{A, B};
    let t = tails();
    let (existing, floor, checkpoint, recovery, discard) = (
        decoded(&t.existing, A),
        decoded(&t.floor, B),
        decoded(&t.checkpoint, A),
        decoded(&t.recovery, A),
        decoded(&t.discard, B),
    );
    assert_eq!(
        select(&t.existing, &t.floor),
        TailSelection::Pair {
            selected: floor,
            stale: existing,
            transition: Transition::FloorRecord
        }
    );
    assert_eq!(
        select(&t.floor, &t.checkpoint),
        TailSelection::Pair {
            selected: checkpoint,
            stale: floor,
            transition: Transition::Completion {
                final_recovery: false
            }
        }
    );
    assert_eq!(
        select(&t.floor, &t.recovery),
        TailSelection::Pair {
            selected: recovery,
            stale: floor,
            transition: Transition::Completion {
                final_recovery: true
            }
        }
    );
    assert_eq!(
        select(&t.existing, &t.discard),
        TailSelection::Pair {
            selected: discard,
            stale: existing,
            transition: Transition::RecoveryWithoutInstallation
        }
    );
    assert_eq!(
        select(&t.existing, &t.floor_epoch_1),
        TailSelection::Contradictory {
            selected: decoded(&t.floor_epoch_1, B),
            stale: existing,
            reason: pair_error(
                Transition::FloorRecord,
                Field::Epoch,
                Problem::Expected {
                    expected: 0,
                    actual: 1
                }
            ),
        }
    );
    assert_eq!(
        select(&t.floor, &t.checkpoint_below_floor),
        TailSelection::Contradictory {
            selected: decoded(&t.checkpoint_below_floor, A),
            stale: floor,
            reason: pair_error(
                Transition::Completion {
                    final_recovery: false
                },
                Field::Generation,
                Problem::Expected {
                    expected: 6,
                    actual: 5
                }
            ),
        }
    );
    // The pair an earlier rule accepted: discard in B, recovery in A.
    assert_eq!(
        select(&t.discard, &t.recovery),
        TailSelection::Contradictory {
            selected: recovery,
            stale: discard,
            reason: pair_error(
                Transition::RecoveryWithoutInstallation,
                Field::Generation,
                Problem::Expected {
                    expected: 5,
                    actual: 6
                }
            ),
        }
    );
    // An invalid floor makes the slot invalid; the other slot is used alone.
    for (block, floor_value) in [(&t.floor_equal_c, 5), (&t.floor_past_bound, 516)] {
        assert_eq!(
            select(&t.existing, block),
            TailSelection::Sole { tail: existing }
        );
        assert_eq!(
            tail::classify_slot(block, B, &ctx()),
            SlotState::Invalid(tail_error(
                4,
                Field::InstallFloor,
                Problem::Range {
                    min: 6,
                    max: 515,
                    actual: floor_value
                }
            ))
        );
    }
}

#[test]
fn successors_after_each_pair() {
    let t = tails();
    let f = fixtures::fixtures();
    let c = ctx();
    let expected_after = |selection: TailSelection| {
        let tail = match selection {
            TailSelection::Pair { selected, .. } | TailSelection::Sole { tail: selected } => {
                selected
            }
            other => panic!("no tail: {other:?}"),
        };
        Expected {
            position: tail.next,
            sequence: tail.c + 1,
            chain: tail.chain,
            epoch: tail.epoch,
        }
    };
    // Tail and floor tail: sequence 6 is found at epoch 0.
    let e = expected_after(select(&t.existing, &t.floor));
    assert!(
        matches!(descriptor::classify(&f.successor, &e, &c), Ok(Successor::Valid(d)) if d.checksum() == C2_SUCCESSOR)
    );
    // Tail and discard tail: the epoch-0 successor is retired history.
    let e = expected_after(select(&t.existing, &t.discard));
    assert_eq!(
        descriptor::classify(&f.successor, &e, &c).map(end),
        Ok(Some(End::Retired { epoch: 0 }))
    );
    // Discard tail and the successor at epoch 1: valid.
    assert!(matches!(
        descriptor::classify(&t.successor_epoch_1, &e, &c),
        Ok(Successor::Valid(_))
    ));
    // Tail and the successor at epoch 1: future epoch.
    let e = expected_after(select(&t.existing, &[0; 4096]));
    assert_eq!(
        descriptor::classify(&t.successor_epoch_1, &e, &c).err(),
        Some(Refusal::FutureEpoch {
            position: 7,
            expected: 0,
            actual: 1
        })
    );
}

fn end(successor: Successor<'_>) -> Option<End> {
    match successor {
        Successor::End(end) => Some(end),
        Successor::Valid(_) => None,
    }
}

#[test]
fn successor_classification_order() {
    let f = fixtures::fixtures();
    let c = ctx();
    let at = |position, sequence| Expected {
        position,
        sequence,
        chain: C2_A,
        epoch: 0,
    };
    let classify = |block: &Block, e: &Expected| descriptor::classify(block, e, &c).map(end);
    assert_eq!(classify(&[0; 4096], &at(7, 6)), Ok(Some(End::Empty)));
    let mut torn = f.successor;
    torn[2000] ^= 1;
    assert!(matches!(
        classify(&torn, &at(7, 6)),
        Ok(Some(End::Incomplete(Error {
            field: Field::Checksum,
            ..
        })))
    ));
    // A descriptor at the wrong place is an incomplete end, not a refusal.
    assert!(matches!(
        classify(&f.descriptor_a, &at(7, 6)),
        Ok(Some(End::Incomplete(Error {
            field: Field::Address,
            ..
        })))
    ));
    // A cursor outside the ring is refused before the block is judged.
    assert!(matches!(
        classify(&f.bitmap_a, &at(1027, 6)),
        Err(Refusal::InvalidPosition {
            error: Error {
                field: Field::Position,
                ..
            }
        })
    ));
    // Same epoch: smaller sequence is an earlier lap, larger is lost-tail
    // evidence, equal with another chain refuses.
    assert_eq!(
        classify(&f.descriptor_a, &at(5, 9)),
        Ok(Some(End::EarlierLap { sequence: 5 }))
    );
    assert_eq!(
        classify(&f.descriptor_a, &at(5, 3)),
        Err(Refusal::LargerSequence {
            position: 5,
            expected: 3,
            actual: 5
        })
    );
    let other_chain = Expected {
        position: 5,
        sequence: 5,
        chain: 0x1122_3345,
        epoch: 0,
    };
    assert_eq!(
        descriptor::classify(&f.descriptor_a, &other_chain, &c).err(),
        Some(Refusal::ChainConflict {
            position: 5,
            sequence: 5,
            expected: 0x1122_3345,
            stored: 0x1122_3344
        })
    );
    // Epoch comes before sequence: a retired descriptor with the right
    // sequence and a wrong chain is not a conflict.
    let later = Expected {
        epoch: 1,
        ..other_chain
    };
    assert_eq!(
        classify(&f.descriptor_a, &later),
        Ok(Some(End::Retired { epoch: 0 }))
    );
    // META2a D1: a sealed descriptor whose body fails refuses.
    let bad_body = {
        let mut b = f.successor;
        b[92] = 7;
        reseal(&mut b);
        b
    };
    assert_eq!(
        classify(&bad_body, &at(7, 6)),
        Err(Refusal::InvalidBody {
            position: 7,
            error: Error {
                structure: Structure::Descriptor,
                address: Some(7),
                index: Some(0),
                field: Field::Kind,
                problem: Problem::Unknown { value: 7 },
            }
        })
    );
}

#[test]
fn transition_predicate_over_the_five_tails() {
    let t = tails();
    let five = [
        ("Tail", decoded(&t.existing, TailSlot::A)),
        ("Floor", decoded(&t.floor, TailSlot::B)),
        ("Checkpoint", decoded(&t.checkpoint, TailSlot::A)),
        ("Recovery", decoded(&t.recovery, TailSlot::A)),
        ("Discard", decoded(&t.discard, TailSlot::B)),
    ];
    let mut valid = vec![];
    for (stale_name, stale) in &five {
        for (newer_name, newer) in &five {
            if newer.k == stale.k + 1 && tail::check_pair(stale, newer).is_ok() {
                valid.push((*stale_name, *newer_name));
            }
        }
    }
    assert_eq!(
        valid,
        [
            ("Tail", "Floor"),
            ("Tail", "Discard"),
            ("Floor", "Checkpoint"),
            ("Floor", "Recovery")
        ]
    );
}

#[test]
fn reachable_history_from_format() {
    let c = ctx();
    let blank = [0; 4096];
    let publish = |k, cp, next, chain, epoch, floor| tail(k, cp, next, chain, epoch, floor);
    // Format: B holds k 1, c 1, next s + 3, chain 0; A is zero.
    let format = publish(1, 1, 5, 0, 0, 0);
    assert!(
        matches!(select_tail(&blank, &format, &c), TailSelection::Sole { tail } if tail.k == 1)
    );
    assert_eq!(select_tail(&blank, &blank, &c), TailSelection::Unformatted);
    // First writable open: nothing to accept, final recovery tail.
    let open = publish(2, 1, 5, 0, 1, 0);
    assert!(matches!(
        select_tail(&open, &format, &c),
        TailSelection::Pair {
            transition: Transition::RecoveryWithoutInstallation,
            ..
        }
    ));
    // Commit 2 at s + 3 with two images.
    let anchor = |generation| {
        let mut out = [0; 4096];
        let value = Anchor {
            inode_root: 1029,
            next_inode: 2,
            inodes: 1,
            directories: 1,
            ..Anchor::default()
        };
        value.encode(generation, &c, &mut out).unwrap();
        out
    };
    let anchor2 = anchor(2);
    let bitmap2 = fixtures::bitmap(1500, 2);
    let d2 = descriptor_at(
        5,
        2,
        0,
        1,
        &[
            metadata(2, stored(&anchor2)),
            metadata(1027, stored(&bitmap2)),
        ],
    );
    let after_open = Expected {
        position: 5,
        sequence: 2,
        chain: 0,
        epoch: 1,
    };
    let Ok(Successor::Valid(desc2)) = descriptor::classify(&d2, &after_open, &c) else {
        panic!()
    };
    assert_eq!(
        image::check_images(&desc2, &[&anchor2, &bitmap2], &c),
        Ok(())
    );
    assert_eq!(
        (desc2.image_address(1, &c), desc2.next_position(&c)),
        (Some(7), Some(8))
    );
    // Checkpoint through 2: floor record, then the checkpoint tail.
    let floor = publish(3, 1, 5, 0, 1, 2);
    assert!(matches!(
        select_tail(&open, &floor, &c),
        TailSelection::Pair {
            transition: Transition::FloorRecord,
            ..
        }
    ));
    let checkpoint = publish(4, 2, 8, desc2.checksum(), 1, 0);
    assert!(matches!(
        select_tail(&checkpoint, &floor, &c),
        TailSelection::Pair {
            transition: Transition::Completion {
                final_recovery: false
            },
            ..
        }
    ));
    // Commit 3, then a crash. Recovery installs it: floor, recovery tail.
    let (anchor3, bitmap3) = (anchor(3), fixtures::bitmap(1500, 3));
    let commit3 = |anchor: &Block, bitmap: &Block| {
        descriptor_at(
            8,
            3,
            desc2.checksum(),
            1,
            &[metadata(2, stored(anchor)), metadata(1027, stored(bitmap))],
        )
    };
    let d3 = commit3(&anchor3, &bitmap3);
    let after_checkpoint = Expected {
        position: 8,
        sequence: 3,
        chain: desc2.checksum(),
        epoch: 1,
    };
    let Ok(Successor::Valid(desc3)) = descriptor::classify(&d3, &after_checkpoint, &c) else {
        panic!()
    };
    assert_eq!(
        image::check_images(&desc3, &[&anchor3, &bitmap3], &c),
        Ok(())
    );
    assert_eq!(desc3.next_position(&c), Some(11));
    let floor3 = publish(5, 2, 8, desc2.checksum(), 1, 3);
    assert!(matches!(
        select_tail(&checkpoint, &floor3, &c),
        TailSelection::Pair {
            transition: Transition::FloorRecord,
            ..
        }
    ));
    let recovered = publish(6, 3, 11, desc3.checksum(), 2, 0);
    let TailSelection::Pair {
        selected,
        transition,
        ..
    } = select_tail(&recovered, &floor3, &c)
    else {
        panic!()
    };
    assert_eq!(
        transition,
        Transition::Completion {
            final_recovery: true
        }
    );
    // The live prefix after the recovery tail is empty, and the old
    // descriptors are retired history when a later lap reaches them.
    let next = Expected {
        position: selected.next,
        sequence: selected.c + 1,
        chain: selected.chain,
        epoch: selected.epoch,
    };
    assert_eq!(
        descriptor::classify(&blank, &next, &c).map(end),
        Ok(Some(End::Empty))
    );
    let lap = Expected {
        position: 5,
        ..next
    };
    assert_eq!(
        descriptor::classify(&d2, &lap, &c).map(end),
        Ok(Some(End::Retired { epoch: 1 }))
    );
    // A separate transaction 3 that logs the images of transaction 2. Its
    // entries match them, so C6 passes, and their generation refuses.
    let stale3 = commit3(&anchor2, &bitmap2);
    let Ok(Successor::Valid(stale)) = descriptor::classify(&stale3, &after_checkpoint, &c) else {
        panic!()
    };
    for (entry, block) in [&anchor2, &bitmap2].into_iter().enumerate() {
        assert_eq!(stale.entry(entry).unwrap().checksum, stored(block));
        assert_eq!(crc(&block[..4092]), stored(block));
    }
    // C2 values computed outside the codecs, also by the Python checker.
    for (name, block, c2) in [
        ("anchor2", &anchor2, 0x9d43_340d),
        ("bitmap2", &bitmap2, 0xd5df_1aef),
        ("d2", &d2, 0xb331_21e2),
        ("anchor3", &anchor3, 0xb99c_0996),
        ("bitmap3", &bitmap3, 0xf100_2774),
        ("d3", &d3, 0x77b5_db49),
        ("d3_stale_images", &stale3, 0xd780_1c4d),
        ("recovered", &recovered, 0xe701_75a3),
    ] {
        assert_eq!(stored(block), c2, "{name}");
        dump(&format!("case_history_{name}"), block);
    }
    assert_eq!(
        image::check_images(&stale, &[&anchor2, &bitmap2], &c).unwrap_err(),
        ImageError::Failure {
            entry: 0,
            error: Error {
                structure: Structure::Envelope,
                address: Some(2),
                index: None,
                field: Field::Generation,
                problem: Problem::Expected {
                    expected: 3,
                    actual: 2
                }
            },
        }
    );
}

#[test]
fn tail_slot_states() {
    let c = ctx();
    let t = tails();
    let state = |block: &Block, slot| tail::classify_slot(block, slot, &c);
    assert_eq!(state(&[0; 4096], TailSlot::A), SlotState::Blank);
    let mut damaged = t.existing;
    damaged[100] = 1;
    assert!(matches!(
        state(&damaged, TailSlot::A),
        SlotState::Invalid(Error {
            structure: Structure::Envelope,
            field: Field::Checksum,
            ..
        })
    ));
    // Each slot's own address is in its envelope.
    assert!(matches!(
        state(&t.existing, TailSlot::B),
        SlotState::Invalid(Error {
            field: Field::Address,
            ..
        })
    ));
    let invalid = |change: &dyn Fn(&mut Block), slot| {
        let mut block = if slot == TailSlot::A {
            t.existing
        } else {
            t.floor
        };
        change(&mut block);
        reseal(&mut block);
        match state(&block, slot) {
            SlotState::Invalid(e) => e,
            other => panic!("{other:?}"),
        }
    };
    let address = |slot| if slot == TailSlot::A { 3 } else { 4 };
    for (change, slot, field, problem) in [
        (
            &(|b: &mut Block| b[64] = 3) as &dyn Fn(&mut Block),
            TailSlot::A,
            Field::PublicationCount,
            Problem::Unknown { value: 3 },
        ),
        (
            &|b: &mut Block| put64(b, 64, 0),
            TailSlot::A,
            Field::PublicationCount,
            Problem::Range {
                min: 1,
                max: u64::MAX,
                actual: 0,
            },
        ),
        (
            &|b: &mut Block| put64(b, 72, 4),
            TailSlot::A,
            Field::NextPosition,
            Problem::Range {
                min: 5,
                max: 1024,
                actual: 4,
            },
        ),
        (
            &|b: &mut Block| put64(b, 72, 1027),
            TailSlot::A,
            Field::NextPosition,
            Problem::Range {
                min: 5,
                max: 1024,
                actual: 1027,
            },
        ),
        (
            &|b: &mut Block| b[84] = 2,
            TailSlot::A,
            Field::TailFlags,
            Problem::Unknown { value: 2 },
        ),
        (
            &|b: &mut Block| b[104] = 1,
            TailSlot::A,
            Field::Reserved,
            Problem::NonzeroReserved { offset: 104 },
        ),
        (
            &|b: &mut Block| b[4091] = 1,
            TailSlot::B,
            Field::Reserved,
            Problem::NonzeroReserved { offset: 4091 },
        ),
        (
            &|b: &mut Block| b[38] = 1,
            TailSlot::B,
            Field::Count,
            Problem::Range {
                min: 0,
                max: 0,
                actual: 1,
            },
        ),
        (
            &|b: &mut Block| b[48] = 0,
            TailSlot::A,
            Field::Generation,
            Problem::Range {
                min: 1,
                max: u64::MAX,
                actual: 0,
            },
        ),
    ] {
        let e = invalid(change, slot);
        assert_eq!(
            (e.address, e.field, e.problem),
            (Some(address(slot)), field, problem)
        );
    }
    // c = 1 needs chain 0.
    let first = invalid(&|b| put64(b, 48, 1), TailSlot::A);
    assert_eq!(
        (first.field, first.problem),
        (
            Field::Chain,
            Problem::Expected {
                expected: 0,
                actual: u64::from(C2_A)
            }
        )
    );
    // A clean flag is a valid field.
    assert!(matches!(
        state(&patch_flags(&t.existing, 1), TailSlot::A),
        SlotState::Valid(t) if t.flags == 1
    ));
    // No valid slot, not both blank: replay refuses.
    assert!(matches!(
        select_tail(&damaged, &[0; 4096], &c),
        TailSelection::NoValidSlot
    ));
}

fn patch_flags(block: &Block, flags: u32) -> Block {
    let mut b = *block;
    put32(&mut b, 84, flags);
    reseal(&mut b);
    b
}

#[test]
fn pair_rules_beyond_the_vectors() {
    let t = tails();
    let existing = *decoded(&t.existing, TailSlot::A);
    let floor = *decoded(&t.floor, TailSlot::B);
    let attempt = |stale: &Tail, newer: Tail| tail::check_pair(&checked(stale), &checked(&newer));
    // Adjacency of k.
    assert_eq!(
        attempt(&existing, Tail { k: 5, ..floor }),
        Err(pair_error(
            Transition::FloorRecord,
            Field::PublicationCount,
            Problem::Expected {
                expected: 3,
                actual: 5
            }
        ))
    );
    // A floor record must raise the floor and keep c, next and chain.
    let raised = Tail {
        k: 4,
        floor: 7,
        ..floor
    };
    assert_eq!(attempt(&floor, raised), Ok(Transition::FloorRecord));
    assert_eq!(
        attempt(&floor, Tail { floor: 6, ..raised }),
        Err(pair_error(
            Transition::FloorRecord,
            Field::InstallFloor,
            Problem::Range {
                min: 7,
                max: u64::MAX,
                actual: 6
            }
        ))
    );
    assert_eq!(
        attempt(&floor, Tail { c: 6, ..raised })
            .unwrap_err()
            .error
            .field,
        Field::Generation
    );
    assert_eq!(
        attempt(&floor, Tail { next: 8, ..raised })
            .unwrap_err()
            .error
            .field,
        Field::NextPosition
    );
    assert_eq!(
        attempt(&floor, Tail { chain: 1, ..raised })
            .unwrap_err()
            .error
            .field,
        Field::Chain
    );
    // Completion: epoch equal or one more, not two.
    let done = Tail {
        k: 4,
        c: 6,
        next: 9,
        chain: C2_SUCCESSOR,
        floor: 0,
        ..floor
    };
    assert_eq!(
        attempt(&floor, Tail { epoch: 2, ..done }),
        Err(pair_error(
            Transition::Completion {
                final_recovery: true
            },
            Field::Epoch,
            Problem::Expected {
                expected: 0,
                actual: 2
            }
        ))
    );
    // Recovery without installation: the epoch steps by exactly one.
    let again = Tail {
        k: 3,
        epoch: 0,
        ..existing
    };
    assert_eq!(
        attempt(&existing, again),
        Err(pair_error(
            Transition::RecoveryWithoutInstallation,
            Field::Epoch,
            Problem::Expected {
                expected: 1,
                actual: 0
            }
        ))
    );
    assert_eq!(
        attempt(&existing, Tail { epoch: 2, ..again })
            .unwrap_err()
            .error
            .field,
        Field::Epoch
    );
    assert_eq!(
        attempt(
            &existing,
            Tail {
                next: 9,
                epoch: 1,
                ..again
            }
        )
        .unwrap_err()
        .error
        .field,
        Field::NextPosition
    );
    // Counter limits: k and the epoch never wrap.
    let last = Tail {
        k: u64::MAX,
        ..existing
    };
    assert_eq!(
        attempt(&last, floor).unwrap_err().error.problem,
        Problem::Overflow
    );
    let old = Tail {
        epoch: u64::MAX,
        ..existing
    };
    assert_eq!(
        attempt(&old, Tail { k: 3, ..old }).unwrap_err().error,
        Error {
            structure: Structure::TailPair,
            address: None,
            index: None,
            field: Field::Epoch,
            problem: Problem::Overflow
        }
    );
    assert_eq!(
        Tail {
            k: u64::MAX - 2,
            ..existing
        }
        .require_publications(2, true),
        Ok(())
    );
    assert_eq!(
        Tail {
            k: u64::MAX - 1,
            ..existing
        }
        .require_publications(2, false)
        .unwrap_err()
        .field,
        Field::PublicationCount
    );
    assert_eq!(
        old.require_publications(1, true).unwrap_err().field,
        Field::Epoch
    );
    assert_eq!(old.require_publications(2, false), Ok(()));
}

fn descriptor_error(index: Option<u16>, field: Field, problem: Problem) -> Error {
    Error {
        structure: Structure::Descriptor,
        address: Some(5),
        index,
        field,
        problem,
    }
}

pub fn encode(header: &Header, entries: &[Entry]) -> Result<Block, Error> {
    let mut out = [0; 4096];
    Descriptor::encode(header, entries, &ctx(), &mut out)?;
    Ok(out)
}

const PLAIN_HEADER: Header = Header {
    position: 5,
    sequence: 7,
    chain: 9,
    data_check: false,
    data_count: 0,
    epoch: 0,
};

pub fn data_entry(home: u64, checksum: u32) -> Entry {
    Entry {
        home,
        checksum,
        kind: Kind::Data,
    }
}

#[test]
fn descriptor_bodies() {
    let c = ctx();
    let many: Vec<_> = (0..251).map(|i| metadata(1029 + i, 0)).collect();
    let full = encode(&PLAIN_HEADER, &many[..250]).unwrap();
    let decoded = Descriptor::decode(&full, 5, Generation::Exactly(7), &c).unwrap();
    assert_eq!(
        (
            decoded.len(),
            decoded.image_address(249, &c),
            decoded.next_position(&c)
        ),
        (250, Some(255), Some(256))
    );
    assert_eq!(decoded.image_address(250, &c), None);
    let range = |actual| Problem::Range {
        min: 1,
        max: 250,
        actual,
    };
    assert_eq!(
        encode(&PLAIN_HEADER, &many).unwrap_err().problem,
        range(251)
    );
    assert_eq!(encode(&PLAIN_HEADER, &[]).unwrap_err().problem, range(0));
    let too_many = {
        let mut b = full;
        b[38] = 251;
        reseal(&mut b);
        b
    };
    assert_eq!(
        Descriptor::decode(&too_many, 5, Generation::Exactly(7), &c)
            .unwrap_err()
            .problem,
        range(251)
    );

    // Homes: kind 1 at the anchor, a bitmap block or the dynamic area;
    // kind 2 in the dynamic area only; unique.
    for home in [2, 1027, 1029, 32_225] {
        assert!(
            encode(&PLAIN_HEADER, &[metadata(home, 0)]).is_ok(),
            "{home}"
        );
    }
    for home in [0, 1, 3, 4, 5, 1024, 1025, 1026, 1028, 32_226] {
        assert_eq!(
            encode(&PLAIN_HEADER, &[metadata(home, 0)]).unwrap_err(),
            descriptor_error(Some(0), Field::Home, Problem::Unsupported { value: home })
        );
    }
    for home in [2, 1027] {
        assert_eq!(
            encode(&PLAIN_HEADER, &[data_entry(home, 0)]).unwrap_err(),
            descriptor_error(Some(0), Field::Home, Problem::Unsupported { value: home })
        );
    }
    assert_eq!(
        encode(
            &PLAIN_HEADER,
            &[metadata(1029, 0), data_entry(1030, 0), metadata(1029, 1)]
        )
        .unwrap_err(),
        descriptor_error(Some(2), Field::Home, Problem::Duplicate { value: 1029 })
    );

    // Entry bytes, flags, data count and position, resealed.
    let one = encode(&PLAIN_HEADER, &[metadata(1029, 0)]).unwrap();
    let decode = |change: fn(&mut Block)| {
        let mut b = one;
        change(&mut b);
        reseal(&mut b);
        Descriptor::decode(&b, 5, Generation::Exactly(7), &c).map(|_| ())
    };
    assert_eq!(
        decode(|b| b[92] = 0),
        Err(descriptor_error(
            Some(0),
            Field::Kind,
            Problem::Unknown { value: 0 }
        ))
    );
    assert_eq!(
        decode(|b| b[92] = 3),
        Err(descriptor_error(
            Some(0),
            Field::Kind,
            Problem::Unknown { value: 3 }
        ))
    );
    assert_eq!(
        decode(|b| b[95] = 1),
        Err(descriptor_error(
            Some(0),
            Field::Reserved,
            Problem::NonzeroReserved { offset: 95 }
        ))
    );
    assert_eq!(
        decode(|b| b[96] = 1),
        Err(descriptor_error(
            None,
            Field::Reserved,
            Problem::NonzeroReserved { offset: 96 }
        ))
    );
    assert_eq!(
        decode(|b| b[4091] = 1),
        Err(descriptor_error(
            None,
            Field::Reserved,
            Problem::NonzeroReserved { offset: 4091 }
        ))
    );
    assert_eq!(
        decode(|b| b[68] = 2),
        Err(descriptor_error(
            None,
            Field::DescriptorFlags,
            Problem::Unknown { value: 2 }
        ))
    );
    assert_eq!(
        decode(|b| b[70] = 1),
        Err(descriptor_error(
            None,
            Field::DataCount,
            Problem::Expected {
                expected: 0,
                actual: 1
            }
        ))
    );
    assert_eq!(
        decode(|b| b[68] = 1),
        Err(descriptor_error(
            None,
            Field::DataCount,
            Problem::Range {
                min: 1,
                max: 256,
                actual: 0
            }
        ))
    );
    assert_eq!(
        decode(|b| {
            b[68] = 1;
            put16(b, 70, 256)
        }),
        Ok(())
    );
    assert_eq!(
        decode(|b| {
            b[68] = 1;
            put16(b, 70, 257)
        }),
        Err(descriptor_error(
            None,
            Field::DataCount,
            Problem::Range {
                min: 1,
                max: 256,
                actual: 257
            }
        ))
    );
    assert_eq!(
        Descriptor::decode(&one, 1025, Generation::Exactly(7), &c).map(|_| ()),
        Err(Error {
            structure: Structure::Descriptor,
            address: Some(1025),
            index: None,
            field: Field::Position,
            problem: Problem::Range {
                min: 5,
                max: 1024,
                actual: 1025
            }
        })
    );
    // Address and sequence are bound by the envelope.
    assert_eq!(
        Descriptor::decode(&one, 6, Generation::Exactly(7), &c)
            .unwrap_err()
            .field,
        Field::Address
    );
    assert_eq!(
        Descriptor::decode(&one, 5, Generation::Exactly(8), &c)
            .unwrap_err()
            .field,
        Field::Generation
    );
}

#[test]
fn hybrid_images_with_data_check() {
    let c = ctx();
    let (image, descriptor) = data_check_transaction();
    let d = Descriptor::decode(&descriptor, 5, Generation::Exactly(7), &c).unwrap();
    let data = data();
    assert_eq!(image::check_images(&d, &[&image, &data], &c), Ok(()));
    let mut out = [DataBlock::default(); 4];
    assert_eq!(
        image::data_check_blocks(&d, &[&image, &data], &c, &mut out),
        Ok(1)
    );
    let expected = DataBlock {
        inode: 2,
        inode_generation: 2,
        logical: 0,
        physical: 1029,
        allocation_generation: 5,
        digest: 0x08d3_fc8d_7e6c_c0ec,
    };
    assert_eq!(out[0], expected);
    assert_eq!(out[0].verify(&c, &data), Ok(()));
    let mut damaged = data;
    damaged[4095] ^= 0xff;
    assert_eq!(
        out[0].verify(&c, &damaged).unwrap_err().field,
        Field::Digest
    );
    assert_eq!(
        image::data_check_blocks(&d, &[&image, &data], &c, &mut out[..0])
            .unwrap_err()
            .problem,
        Problem::Capacity {
            capacity: 0,
            actual: 1
        }
    );

    // Incomplete set: a missing image is a failure, judged by the table.
    assert_eq!(
        image::check_images(&d, &[&image], &c),
        Err(ImageError::Failure {
            entry: 1,
            error: Error {
                structure: Structure::Image,
                address: Some(1029),
                index: None,
                field: Field::Count,
                problem: Problem::Expected {
                    expected: 2,
                    actual: 1
                }
            },
        })
    );
    // C7 fails: a failure.
    assert!(matches!(
        image::check_images(&d, &[&image, &damaged], &c),
        Err(ImageError::Failure {
            entry: 1,
            error: Error {
                field: Field::ImageChecksum,
                ..
            }
        })
    ));
    // Step 1 runs for every image before any binding: a failed kind-1 image
    // is reported even though the binding would also fail.
    let mut bad_image = image;
    bad_image[600] ^= 1;
    assert!(matches!(
        image::check_images(&d, &[&bad_image, &data], &c),
        Err(ImageError::Failure { entry: 0, .. })
    ));
}

/// A data-check transaction 7 at position 5 with these entries.
fn transaction(entries: &[Entry], data_count: u16) -> Block {
    let header = Header {
        position: 5,
        sequence: 7,
        chain: 1,
        data_check: data_count > 0,
        data_count,
        epoch: 0,
    };
    encode(&header, entries).unwrap()
}

fn extent_image(items: &[ItemSpec<'_>]) -> Block {
    let mut out = [0; 4096];
    let expect = tree(
        Magic::Extent,
        0,
        1034,
        astrafs_core::format2::envelope::Owner::Inode {
            number: 2,
            generation: 2,
        },
        7,
    );
    ExtentLeaf::encode(
        &owned(Magic::Extent, 1034, 7, 2, 2),
        items,
        &expect,
        &ctx(),
        &mut out,
    )
    .unwrap();
    out
}

fn written(logical: u64, physical: u64, blocks: u32, data_generation: u64) -> Item {
    Item {
        logical,
        physical,
        blocks,
        state: State::Written,
        allocation_generation: 5,
        data_generation,
    }
}

#[test]
fn kind_two_binding_in_isolation() {
    let c = ctx();
    let data = data();
    let good = astrafs_core::format2::mapping::Binding {
        volume_id: VOLUME,
        group: 1,
        inode: 2,
        inode_generation: 2,
        logical: 0,
        physical: 1029,
        allocation_generation: 5,
    }
    .digest(&data);
    let contradiction = |actual| Error {
        structure: Structure::HybridBinding,
        address: Some(1029),
        index: None,
        field: Field::Item,
        problem: Problem::Expected {
            expected: 1,
            actual,
        },
    };
    let check = |leaf: &Block, data_block: &Block, context| {
        let d = transaction(
            &[
                metadata(1034, stored(leaf)),
                data_entry(1029, crc(data_block)),
            ],
            0,
        );
        let decoded = Descriptor::decode(&d, 5, Generation::Exactly(7), context).unwrap();
        image::check_images(&decoded, &[leaf, data_block], context)
    };
    // One written item of transaction 7 maps the home, and C8 passes.
    let one = extent_image(&[ItemSpec {
        item: written(0, 1029, 1, 7),
        digests: &[good],
    }]);
    assert_eq!(check(&one, &data, &c), Ok(()));
    // C7 passes, C8 fails: a failed image, not a contradiction.
    let mut other = data;
    other[7] ^= 1;
    assert!(matches!(
        check(&one, &other, &c),
        Err(ImageError::Failure {
            entry: 1,
            error: Error {
                structure: Structure::DataDigest,
                ..
            }
        })
    ));
    // C7 alone never binds: no item of this transaction maps the home.
    let stale = extent_image(&[ItemSpec {
        item: written(0, 1029, 1, 6),
        digests: &[good],
    }]);
    assert_eq!(
        check(&stale, &data, &c),
        Err(ImageError::Contradiction {
            entry: 1,
            error: contradiction(0)
        })
    );
    let elsewhere = extent_image(&[ItemSpec {
        item: written(0, 1030, 1, 7),
        digests: &[good],
    }]);
    assert_eq!(
        check(&elsewhere, &data, &c),
        Err(ImageError::Contradiction {
            entry: 1,
            error: contradiction(0)
        })
    );
    // Two items map it: a contradiction too.
    let two = extent_image(&[
        ItemSpec {
            item: written(0, 1029, 1, 7),
            digests: &[good],
        },
        ItemSpec {
            item: written(1, 1029, 1, 7),
            digests: &[good],
        },
    ]);
    assert_eq!(
        check(&two, &data, &c),
        Err(ImageError::Contradiction {
            entry: 1,
            error: contradiction(2)
        })
    );
    // The item's later blocks bind by offset.
    let wide = extent_image(&[ItemSpec {
        item: written(0, 1028 + 1, 2, 7),
        digests: &[good, 0],
    }]);
    assert_eq!(check(&wide, &data, &c), Ok(()));
    // Kind 2 without INTEGRITY contradicts the binding in every case.
    let plain = context(PLAIN);
    let bitmap = fixtures::bitmap(1500, 7);
    let d = transaction(
        &[
            metadata(1027, stored(&bitmap)),
            data_entry(1029, crc(&data)),
        ],
        0,
    );
    let decoded = Descriptor::decode(&d, 5, Generation::Exactly(7), &plain).unwrap();
    assert_eq!(
        image::check_images(&decoded, &[&bitmap, &data], &plain),
        Err(ImageError::Contradiction {
            entry: 1,
            error: Error {
                structure: Structure::HybridBinding,
                address: Some(1029),
                index: None,
                field: Field::Kind,
                problem: Problem::Unsupported { value: 2 }
            },
        })
    );
}

#[test]
fn data_check_block_sets() {
    let c = ctx();
    let blocks = |leaf: &Block, count: u16, out: &mut [DataBlock]| {
        let d = transaction(&[metadata(1034, stored(leaf))], count);
        let decoded = Descriptor::decode(&d, 5, Generation::Exactly(7), &c).unwrap();
        assert_eq!(image::check_images(&decoded, &[leaf], &c), Ok(()));
        image::data_check_blocks(&decoded, &[leaf], &c, out)
    };
    let dc = |field, problem| {
        Err(Error {
            structure: Structure::DataCheck,
            address: Some(5),
            index: None,
            field,
            problem,
        })
    };
    let mut out = [DataBlock::default(); 8];
    // Every block of the items this transaction wrote; older data skipped.
    let leaf = extent_image(&[
        ItemSpec {
            item: written(0, 1029, 2, 7),
            digests: &[10, 11],
        },
        ItemSpec {
            item: written(2, 1100, 1, 6),
            digests: &[12],
        },
        ItemSpec {
            item: Item {
                state: State::Unwritten,
                data_generation: 0,
                ..written(3, 1200, 4, 0)
            },
            digests: &[],
        },
    ]);
    assert_eq!(blocks(&leaf, 2, &mut out), Ok(2));
    assert_eq!(
        out[1],
        DataBlock {
            inode: 2,
            inode_generation: 2,
            logical: 1,
            physical: 1030,
            allocation_generation: 5,
            digest: 11
        }
    );
    assert_eq!(
        blocks(&leaf, 3, &mut out),
        dc(
            Field::DataCount,
            Problem::Expected {
                expected: 3,
                actual: 2
            }
        )
    );
    assert_eq!(
        blocks(&leaf, 1, &mut out),
        dc(
            Field::DataCount,
            Problem::Expected {
                expected: 1,
                actual: 2
            }
        )
    );
    // A transaction without the flag verifies nothing.
    assert_eq!(blocks(&leaf, 0, &mut out), Ok(0));
    // The same block from two images counts once; a different binding for
    // it refuses.
    let inode = inode_block(&mixed_records(7), 7, &c).unwrap();
    let same = extent_image(&[ItemSpec {
        item: written(0, 1029, 1, 7),
        digests: &[0x08d3_fc8d_7e6c_c0ec],
    }]);
    let differs = extent_image(&[ItemSpec {
        item: written(0, 1029, 1, 7),
        digests: &[1],
    }]);
    let pair = |leaf: &Block, out: &mut [DataBlock]| {
        let d = transaction(
            &[metadata(1035, stored(&inode)), metadata(1034, stored(leaf))],
            1,
        );
        let decoded = Descriptor::decode(&d, 5, Generation::Exactly(7), &c).unwrap();
        image::data_check_blocks(&decoded, &[&inode, leaf], &c, out)
    };
    assert_eq!(pair(&same, &mut out), Ok(1));
    assert_eq!(
        pair(&differs, &mut out),
        Err(Error {
            structure: Structure::DataCheck,
            address: Some(5),
            index: None,
            field: Field::Physical,
            problem: Problem::Duplicate { value: 1029 }
        })
    );
}

#[test]
fn data_check_ring_budget() {
    let c = ctx();
    let header = Header {
        data_check: true,
        data_count: 256,
        ..PLAIN_HEADER
    };
    let block = encode(&header, &[metadata(1029, 0)]).unwrap();
    let d = Descriptor::decode(&block, 5, Generation::Exactly(7), &c).unwrap();
    let mut budget = DataBudget::new(&c);
    for _ in 0..3 {
        budget.admit(&d).unwrap();
    }
    assert_eq!(budget.used(), 768);
    assert_eq!(
        budget.admit(&d),
        Err(Error {
            structure: Structure::Descriptor,
            address: Some(5),
            index: None,
            field: Field::DataCount,
            problem: Problem::Range {
                min: 0,
                max: 1022,
                actual: 1024
            }
        })
    );
    assert_eq!(budget.used(), 768);
}

/// The selection rules over all four blocks, against a plain restatement.
/// Each block holds one of its own publications or nothing usable.
#[test]
fn four_blocks_select_the_newest_publication() {
    let c = ctx();
    let base = Tail {
        k: 2,
        c: 5,
        next: 7,
        chain: C2_A,
        flags: 0,
        epoch: 1,
        floor: 0,
    };
    // A history: open, floor record, checkpoint, floor record.
    let done = Tail {
        k: 4,
        c: 6,
        next: 9,
        chain: C2_SUCCESSOR,
        ..base
    };
    let history = [
        base,
        Tail {
            k: 3,
            floor: 6,
            ..base
        },
        done,
        Tail {
            k: 5,
            floor: 8,
            ..done
        },
    ];
    let choices = |slot: TailSlot| {
        let own = history.iter().filter(move |t| t.slot() == slot.primary());
        let mut out: Vec<_> = own
            .map(|t| {
                let mut block = [0; 4096];
                t.encode_at(slot, &c, &mut block).unwrap();
                (Some(*t), tail::classify_slot(&block, slot, &c))
            })
            .collect();
        // Another floor or epoch under the same count.
        let mut other = out.last().unwrap().0.unwrap();
        other.epoch += 1;
        let mut block = [0; 4096];
        other.encode_at(slot, &c, &mut block).unwrap();
        out.push((Some(other), tail::classify_slot(&block, slot, &c)));
        out.push((None, SlotState::Blank));
        block[100] ^= 1;
        out.push((None, tail::classify_slot(&block, slot, &c)));
        out
    };
    let all = TailSlot::ALL.map(choices);
    let mut seen = [0; 6];
    for a in &all[0] {
        for b in &all[1] {
            for ma in &all[2] {
                for mb in &all[3] {
                    let four = [a, b, ma, mb];
                    let got = Slots::select(four.map(|x| x.1));
                    let tails: Vec<Tail> = four.iter().filter_map(|x| x.0).collect();
                    let newest = tails.iter().map(|t| t.k).max();
                    let of =
                        |k| -> Vec<Tail> { tails.iter().filter(|t| t.k == k).copied().collect() };
                    let differ = |v: &[Tail]| v.iter().any(|t| *t != v[0]);
                    let (new, old) = match newest {
                        Some(k) => (of(k), of(k - 1)),
                        None => (vec![], vec![]),
                    };
                    let i = match got.selection {
                        TailSelection::Unformatted => {
                            assert!(four.iter().all(|x| x.1 == SlotState::Blank));
                            0
                        }
                        TailSelection::NoValidSlot => {
                            assert!(tails.is_empty());
                            1
                        }
                        TailSelection::CopiesDiffer { k, .. } => {
                            assert!(if differ(&new) {
                                k == new[0].k
                            } else {
                                differ(&old) && k == old[0].k
                            });
                            2
                        }
                        TailSelection::Sole { tail } => {
                            assert!(*tail == new[0] && !differ(&new) && old.is_empty());
                            3
                        }
                        TailSelection::Pair {
                            selected, stale, ..
                        } => {
                            assert!(*selected == new[0] && *stale == old[0]);
                            assert!(!differ(&new) && !differ(&old));
                            4
                        }
                        TailSelection::Contradictory {
                            selected, stale, ..
                        } => {
                            assert!(*selected == new[0] && *stale == old[0]);
                            assert!(tail::check_pair(&stale, &selected).is_err());
                            5
                        }
                        TailSelection::CleanContradiction => panic!("no clean flag"),
                    };
                    seen[i] += 1;
                    // The lost copies are those that do not hold the tail.
                    let lost: Vec<TailSlot> = got.lost_copies().collect();
                    let want: Vec<TailSlot> = match got.selected() {
                        Some(t) => TailSlot::ALL
                            .into_iter()
                            .zip(four)
                            .filter(|(s, x)| s.primary() == t.slot() && x.0 != Some(**t))
                            .map(|(s, _)| s)
                            .collect(),
                        None => vec![],
                    };
                    assert_eq!(lost, want);
                }
            }
        }
    }
    assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
    assert_eq!(seen.iter().sum::<usize>(), 625);
}

/// A copy is bound to its own block, and the encoder keeps the parity.
#[test]
fn a_mirror_has_its_own_address() {
    let c = ctx();
    let t = tails();
    let states = TailSlot::ALL.map(|slot| tail::classify_slot(&t.floor_mirror, slot, &c));
    assert!(matches!(states[3], SlotState::Valid(_)));
    for state in &states[..3] {
        assert!(matches!(
            state,
            SlotState::Invalid(Error {
                field: Field::Address,
                ..
            })
        ));
    }
    let floor = *decoded(&t.floor_mirror, TailSlot::MirrorB);
    assert_eq!(floor, *decoded(&t.floor, TailSlot::B));
    let mut out = [0xa5; 4096];
    for slot in [TailSlot::A, TailSlot::MirrorA] {
        let error = floor.encode_at(slot, &c, &mut out).unwrap_err();
        assert_eq!(error.field, Field::PublicationCount);
        assert_eq!(out, [0; 4096]);
    }
}

/// Which blocks are evidence, against each field of the rule.
#[test]
fn gap_evidence_needs_a_valid_newer_descriptor() {
    let c = ctx();
    let at = |position, sequence, epoch| {
        descriptor_at(position, sequence, 9, epoch, &[metadata(1030, 1)])
    };
    for epoch in 0..4 {
        for sequence in 1..9 {
            let block = at(20, sequence, epoch);
            let newer = epoch > 1 || epoch == 1 && sequence > 5;
            assert_eq!(
                descriptor::gap_evidence(&block, 20, 1, 5, &c),
                newer.then_some((epoch, sequence))
            );
            // Another position, a tear and a body that is not valid.
            assert_eq!(descriptor::gap_evidence(&block, 21, 1, 5, &c), None);
            let mut torn = block;
            torn[600] ^= 1;
            assert_eq!(descriptor::gap_evidence(&torn, 20, 1, 5, &c), None);
            let mut body = block;
            body[92] = 9;
            reseal(&mut body);
            assert_eq!(descriptor::gap_evidence(&body, 20, 1, 5, &c), None);
        }
    }
    assert_eq!(descriptor::gap_evidence(&[0; 4096], 20, 0, 0, &c), None);
}
