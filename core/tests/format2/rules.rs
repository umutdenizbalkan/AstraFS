// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The META2a journal rules T1 (clean flag) and D1 (sealed descriptor with
//! an invalid body), install floors near `u64::MAX`, the cursor guard and the
//! precedence of image failures over binding contradictions. The expected
//! values are written out or computed in `u128`, never taken from the codecs.
//! Blocks named `case_*` are also built by `tools/format2_vectors.py`.

use super::fixtures::{self, C2_A, descriptor_at, metadata, tail};
use super::journal::{checked, data_entry, decoded, pair_error, tail_error};
use super::support::*;
use astrafs_core::{
    Block,
    format2::{
        Error, Field, Problem, Structure,
        envelope::{Generation, Magic, Owner},
        inode::{FORK, InodeLeaf, InodeRecord, fork, mode},
        journal::{
            descriptor::{self, Descriptor, End, Entry, Expected, Header, Refusal, Successor},
            image::{self, ImageError},
            tail::{
                self, CheckedTail, CleanContradiction, PairError, SlotState, Tail, TailSelection,
                Transition,
            },
        },
        layout::TailSlot::{self, A, B},
        mapping::{InlineItems, Item, ItemSpec, State},
    },
};

const MAX: u64 = u64::MAX;

fn flagged(mut tail: Tail, clean: bool) -> Tail {
    tail.flags = clean.into();
    tail
}

/// Bytes of a tail the encoder may refuse, sealed here.
fn sealed(t: &Tail) -> Block {
    let mut block = tail(2 + t.k % 2, 5, 7, C2_A, 0, 0);
    for (at, value) in [
        (48, t.c),
        (64, t.k),
        (72, t.next),
        (88, t.epoch),
        (96, t.floor),
    ] {
        put64(&mut block, at, value);
    }
    put32(&mut block, 80, t.chain);
    put32(&mut block, 84, t.flags);
    reseal(&mut block);
    block
}

fn select(first: &Tail, second: &Tail) -> TailSelection {
    let (first, second) = (sealed(first), sealed(second));
    let c = ctx();
    // The addresses name the slots: block 3 is A, block 4 is B.
    if first[8] == 3 {
        tail::select_tail(&first, &second, &c)
    } else {
        tail::select_tail(&second, &first, &c)
    }
}

const BASE: Tail = Tail {
    k: 2,
    c: 5,
    next: 7,
    chain: C2_A,
    flags: 0,
    epoch: 0,
    floor: 0,
};

/// Every transition in both slot orders, with both values of the clean flag
/// on each side.
#[test]
fn clean_flag_across_every_transition() {
    use Transition::{Completion, FloorRecord, RecoveryWithoutInstallation};
    let floor = Tail { floor: 6, ..BASE };
    let done = Tail {
        c: 6,
        next: 9,
        chain: 0xa0ee_e6eb,
        ..BASE
    };
    // stale, newer, transition, and whether the newer slot may be clean.
    let table = [
        (BASE, floor, FloorRecord, false),
        (floor, Tail { floor: 7, ..BASE }, FloorRecord, false),
        (
            floor,
            done,
            Completion {
                final_recovery: false,
            },
            true,
        ),
        (
            floor,
            Tail { epoch: 1, ..done },
            Completion {
                final_recovery: true,
            },
            false,
        ),
        (
            BASE,
            Tail { epoch: 1, ..BASE },
            RecoveryWithoutInstallation,
            false,
        ),
    ];
    let mut outcomes = [0; 3];
    for k in [2, 3] {
        for (stale, newer, transition, may_be_clean) in table {
            for (was, is) in [(false, false), (false, true), (true, false), (true, true)] {
                let stale = flagged(Tail { k, ..stale }, was);
                let newer = flagged(Tail { k: k + 1, ..newer }, is);
                let got = select(&stale, &newer);
                let row = format!("{transition:?} k {k} clean {was} -> {is}: {got:?}");
                // An active floor may never be clean, on either side.
                if (was && stale.floor != 0) || (is && newer.floor != 0) {
                    assert!(
                        matches!(got, TailSelection::CleanContradiction { .. }),
                        "{row}"
                    );
                    outcomes[0] += 1;
                } else if is && !may_be_clean {
                    let reason = pair_error(
                        transition,
                        Field::TailFlags,
                        Problem::Expected {
                            expected: 0,
                            actual: 1,
                        },
                    );
                    assert_eq!(
                        got,
                        TailSelection::Contradictory {
                            selected: checked(&newer),
                            stale: checked(&stale),
                            reason
                        },
                        "{row}"
                    );
                    outcomes[1] += 1;
                } else {
                    assert_eq!(
                        got,
                        TailSelection::Pair {
                            selected: checked(&newer),
                            stale: checked(&stale),
                            transition
                        },
                        "{row}"
                    );
                    outcomes[2] += 1;
                }
            }
        }
    }
    // Per order: 2 + 3 + 2 + 2 clean floors, 1 + 2 contradictions and 8 pairs.
    assert_eq!(outcomes, [18, 6, 16]);

    // No publication changes only the flag, in either direction.
    for (was, is) in [(false, true), (true, false), (true, true), (false, false)] {
        let got = select(&flagged(BASE, was), &flagged(Tail { k: 3, ..BASE }, is));
        assert!(
            matches!(
                got,
                TailSelection::Contradictory {
                    reason: PairError {
                        attempted: RecoveryWithoutInstallation,
                        error: Error {
                            field: Field::Epoch,
                            ..
                        }
                    },
                    ..
                }
            ),
            "{got:?}"
        );
    }
    // Every other flag bit is reserved, alone or beside the clean bit.
    for bit in 1..32 {
        for flags in [1 << bit, 1 << bit | 1] {
            assert_eq!(
                Tail::decode(&sealed(&Tail { flags, ..BASE }), A, &ctx()).unwrap_err(),
                tail_error(3, Field::TailFlags, Problem::Unknown { value: 1 << bit })
            );
        }
    }
}

/// A sealed floor record with the clean flag is a contradiction, never a
/// missing slot, whatever the other slot holds.
#[test]
fn a_clean_floor_never_exposes_the_other_slot() {
    let c = ctx();
    let clean = Tail {
        k: 3,
        floor: 6,
        flags: 1,
        ..BASE
    };
    let block = sealed(&clean);
    dump("case_floor_clean", &block);
    let error = tail_error(
        4,
        Field::TailFlags,
        Problem::Expected {
            expected: 0,
            actual: 1,
        },
    );
    let state = SlotState::CleanContradiction {
        tail: clean,
        reason: CleanContradiction::ActiveFloor,
        error,
    };
    assert_eq!(tail::classify_slot(&block, B, &c), state);
    assert_eq!(Tail::decode(&block, B, &c), Err(error));
    let mut out = [0xa5; 4096];
    assert_eq!(clean.encode(&c, &mut out), Err(error));
    assert_eq!(out, [0; 4096]);

    let older = tail(2, 5, 7, C2_A, 0, 0);
    let mut damaged = older;
    damaged[200] ^= 1;
    let completed = tail(4, 6, 9, 0xa0ee_e6eb, 0, 0);
    // An older tail, a blank slot, a damaged one and a completion.
    for other in [older, [0; 4096], damaged, completed] {
        let a = tail::classify_slot(&other, A, &c);
        assert_eq!(
            tail::select_tail(&other, &block, &c),
            TailSelection::CleanContradiction { a, b: state }
        );
    }
    // The same in slot A, with the sole-slot cases in B.
    let in_a = sealed(&Tail { k: 4, ..clean });
    for other in [[0; 4096], tail(3, 5, 7, C2_A, 0, 6), tail(5, 6, 9, 7, 1, 0)] {
        assert!(matches!(
            tail::select_tail(&in_a, &other, &c),
            TailSelection::CleanContradiction {
                a: SlotState::CleanContradiction {
                    reason: CleanContradiction::ActiveFloor,
                    ..
                },
                ..
            }
        ));
    }
    // Only an otherwise well-formed floor counts. Unsealed bytes, another
    // broken field or a floor outside the bound stay an invalid slot.
    let mut unsealed = block;
    unsealed[84] = 0;
    let bad_next = sealed(&Tail { next: 4, ..clean });
    let past = sealed(&Tail {
        floor: 517,
        ..clean
    });
    let mut trailing = block;
    trailing[4000] = 1;
    reseal(&mut trailing);
    for other in [unsealed, bad_next, past, trailing] {
        assert!(matches!(
            tail::select_tail(&older, &other, &c),
            TailSelection::Sole {
                other: SlotState::Invalid(_),
                ..
            }
        ));
    }
}

/// The tail that format writes.
const FIRST: Tail = Tail {
    k: 1,
    c: 1,
    next: 5,
    chain: 0,
    flags: 0,
    epoch: 0,
    floor: 0,
};

/// `c = 1` with no floor: nothing has been checkpointed, so CLEAN has nothing
/// to describe. The slot contradicts itself and hides no other slot.
#[test]
fn the_clean_flag_needs_a_completed_checkpoint() {
    let c = ctx();
    let expected = |address| {
        tail_error(
            address,
            Field::TailFlags,
            Problem::Expected {
                expected: 0,
                actual: 1,
            },
        )
    };
    let in_a = Tail {
        k: 2,
        epoch: 1,
        ..FIRST
    };
    // Address, slot, tail, and the C2 with the flag clear and set.
    for (address, slot, name, t, clear, set) in [
        (4, B, "b", FIRST, 0x7453_698c, 0xac62_776b),
        (3, A, "a", in_a, 0x1983_5d27, 0xc1b2_43c0),
    ] {
        let clean = flagged(t, true);
        let (plain, block) = (sealed(&t), sealed(&clean));
        assert_eq!((stored(&plain), stored(&block)), (clear, set));
        dump(&format!("case_initial_{name}"), &plain);
        dump(&format!("case_initial_clean_{name}"), &block);
        assert_eq!(Tail::decode(&plain, slot, &c).map(|d| *d), Ok(t));
        let error = expected(address);
        let state = SlotState::CleanContradiction {
            tail: clean,
            reason: CleanContradiction::NoCheckpoint,
            error,
        };
        assert_eq!(tail::classify_slot(&block, slot, &c), state);
        assert_eq!(Tail::decode(&block, slot, &c), Err(error));
        let mut out = [0xa5; 4096];
        assert_eq!(clean.encode(&c, &mut out), Err(error));
        assert_eq!(out, [0; 4096]);

        // The peers: blank (a sole slot), damaged, the previous publication,
        // a legal recovery, a legal floor and another contradiction. The
        // flagged slot is newer than some and staler than others.
        let peer = |k| Tail { k, ..t };
        let mut damaged = sealed(&peer(t.k + 1));
        damaged[200] ^= 1;
        let recovery = sealed(&Tail {
            epoch: t.epoch + 1,
            ..peer(t.k + 1)
        });
        let floor = sealed(&Tail {
            floor: 2,
            ..peer(t.k + 1)
        });
        let far = sealed(&peer(t.k + 3));
        let both = sealed(&flagged(peer(t.k + 1), true));
        let mut peers = vec![[0; 4096], damaged, recovery, floor, far, both];
        if t.k > 1 {
            peers.push(sealed(&FIRST));
        }
        let other_slot = if slot == A { B } else { A };
        for other in peers {
            let peer_state = tail::classify_slot(&other, other_slot, &c);
            let (got, a, b) = if slot == A {
                (tail::select_tail(&block, &other, &c), state, peer_state)
            } else {
                (tail::select_tail(&other, &block, &c), peer_state, state)
            };
            assert_eq!(got, TailSelection::CleanContradiction { a, b });
        }
        // With the flag clear, the same successors are legal.
        for (newer, transition) in [
            (&recovery, Transition::RecoveryWithoutInstallation),
            (&floor, Transition::FloorRecord),
        ] {
            let got = if slot == A {
                tail::select_tail(&plain, newer, &c)
            } else {
                tail::select_tail(newer, &plain, &c)
            };
            assert!(
                matches!(got, TailSelection::Pair { transition: t, .. } if t == transition),
                "{got:?}"
            );
        }

        // A legal floor at c = 1 stays valid, and with CLEAN it is the
        // active-floor contradiction.
        let floored = Tail { floor: 2, ..t };
        assert_eq!(
            tail::classify_slot(&sealed(&floored), slot, &c),
            SlotState::Valid(checked(&floored))
        );
        let floored = flagged(floored, true);
        assert_eq!(
            tail::classify_slot(&sealed(&floored), slot, &c),
            SlotState::CleanContradiction {
                tail: floored,
                reason: CleanContradiction::ActiveFloor,
                error,
            }
        );

        // Another fault of its own keeps the slot an ordinary invalid one.
        let mut unsealed = block;
        unsealed[4092] ^= 1;
        let mut trailing = block;
        trailing[4000] = 1;
        reseal(&mut trailing);
        for bad in [
            unsealed,
            trailing,
            sealed(&Tail { next: 4, ..clean }),
            sealed(&Tail { chain: 1, ..clean }),
            sealed(&Tail { flags: 3, ..clean }),
        ] {
            assert!(matches!(
                tail::classify_slot(&bad, slot, &c),
                SlotState::Invalid(_)
            ));
        }

        // From c = 2 on, a zero floor and CLEAN pass the local check, and a
        // single candidate stays `Sole`.
        let two = flagged(
            Tail {
                c: 2,
                chain: 9,
                ..t
            },
            true,
        );
        let (block, blank) = (sealed(&two), [0; 4096]);
        let got = if slot == A {
            tail::select_tail(&block, &blank, &c)
        } else {
            tail::select_tail(&blank, &block, &c)
        };
        assert_eq!(
            got,
            TailSelection::Sole {
                tail: checked(&two),
                other: SlotState::Blank
            }
        );
    }
}

/// A clean checkpoint, then a commit that leaves the tail alone: the flag
/// still describes the homes at `c`, and says nothing about the ring.
#[test]
fn a_commit_after_a_clean_checkpoint_keeps_its_tail() {
    let c = ctx();
    let floor = Tail {
        k: 3,
        floor: 6,
        ..BASE
    };
    let clean = Tail {
        k: 4,
        c: 6,
        next: 9,
        chain: 0xa0ee_e6eb,
        flags: 1,
        ..BASE
    };
    let TailSelection::Pair { selected, .. } = select(&floor, &clean) else {
        panic!()
    };
    assert_eq!((selected.flags, selected.c), (1, 6));
    let expected = Expected {
        position: selected.next,
        sequence: selected.c + 1,
        chain: selected.chain,
        epoch: selected.epoch,
    };
    let commit = descriptor_at(9, 7, 0xa0ee_e6eb, 0, &[metadata(1027, 1)]);
    assert!(matches!(
        descriptor::classify(&commit, &expected, &c),
        Ok(Successor::Valid(d)) if d.header().sequence == 7
    ));
    // The next checkpoint starts with a floor record, which clears it.
    let next = Tail {
        k: 5,
        flags: 0,
        floor: 7,
        ..clean
    };
    assert!(matches!(
        select(&clean, &next),
        TailSelection::Pair {
            transition: Transition::FloorRecord,
            ..
        }
    ));
}

/// `c < a <= c + 511` at `J = 1024`, with the bound computed in `u128`.
#[test]
fn install_floor_bound_up_to_the_largest_sequence() {
    let c = ctx();
    let decode = |sequence, floor| {
        let t = Tail {
            k: 3,
            c: sequence,
            chain: 5,
            floor,
            ..BASE
        };
        let block = sealed(&t);
        let result = Tail::decode(&block, B, &c).map(|t| *t);
        let mut out = [0xa5; 4096];
        assert_eq!(t.encode(&c, &mut out), result.map(|_| ()));
        assert_eq!(out, if result.is_ok() { block } else { [0; 4096] });
        result.map(|t| t.floor)
    };
    dump(
        "case_floor_near_max",
        &sealed(&Tail {
            k: 3,
            c: MAX - 100,
            chain: 5,
            epoch: 1,
            floor: MAX - 50,
            ..BASE
        }),
    );
    let accepted = [
        (MAX - 100, MAX - 50),
        (MAX - 100, MAX),
        (MAX - 511, MAX),
        (MAX - 511, MAX - 510),
        (MAX - 512, MAX - 1),
        (MAX - 1, MAX),
        (MAX, 0),
        (MAX - 1, 0),
        (5, 6),
        (5, 516),
    ];
    let refused = [
        (MAX - 100, MAX - 100),
        (MAX - 100, MAX - 101),
        (MAX - 100, 1),
        (MAX - 512, MAX),
        (MAX - 513, MAX - 1),
        (MAX - 1, MAX - 1),
        (MAX, MAX),
        (MAX, MAX - 1),
        (MAX, 1),
        (5, 5),
        (5, 4),
        (5, 517),
        (5, MAX),
    ];
    for (sequence, floor) in accepted {
        assert_eq!(decode(sequence, floor), Ok(floor), "c {sequence} a {floor}");
    }
    for (sequence, floor) in refused {
        let (wide, a) = (u128::from(sequence), u128::from(floor));
        assert!(!(wide < a && a <= wide + 511), "the table");
        let problem = if sequence == MAX {
            // No larger value exists, so there is no range to print.
            Problem::Order {
                previous: MAX,
                actual: floor,
            }
        } else {
            Problem::Range {
                min: sequence + 1,
                max: (wide + 511).min(MAX.into()) as u64,
                actual: floor,
            }
        };
        assert_eq!(
            decode(sequence, floor),
            Err(tail_error(4, Field::InstallFloor, problem)),
            "c {sequence} a {floor}"
        );
    }
}

/// Both tails meet the bound alone. The pair has no larger floor to move to,
/// and the refusal must neither panic nor wrap.
#[test]
fn a_second_floor_at_the_largest_sequence_contradicts() {
    let stale = Tail {
        k: 2,
        c: MAX - 511,
        next: 7,
        chain: 5,
        flags: 0,
        epoch: 1,
        floor: MAX,
    };
    let newer = Tail { k: 3, ..stale };
    let (a, b) = (sealed(&stale), sealed(&newer));
    assert_eq!((stored(&a), stored(&b)), (0x9e11_e26b, 0x434f_fad8));
    dump("case_floor_max_a", &a);
    dump("case_floor_max_b", &b);
    let refused = |actual| {
        pair_error(
            Transition::FloorRecord,
            Field::InstallFloor,
            Problem::Order {
                previous: MAX,
                actual,
            },
        )
    };
    assert_eq!(
        tail::select_tail(&a, &b, &ctx()),
        TailSelection::Contradictory {
            selected: decoded(&b, B),
            stale: decoded(&a, A),
            reason: refused(MAX),
        }
    );
    let lower = checked(&Tail {
        floor: MAX - 1,
        ..newer
    });
    assert_eq!(
        tail::check_pair(&decoded(&a, A), &lower),
        Err(refused(MAX - 1))
    );
    // One below the limit still has exactly one successor.
    let below = checked(&Tail {
        floor: MAX - 1,
        ..stale
    });
    assert_eq!(
        tail::check_pair(&below, &decoded(&b, B)),
        Ok(Transition::FloorRecord)
    );
    // The counters are a separate matter: this floor can still be cleared.
    let pair = |stale: CheckedTail, newer: &Tail| tail::check_pair(&stale, &checked(newer));
    assert_eq!(
        pair(
            decoded(&a, A),
            &Tail {
                c: MAX,
                floor: 0,
                ..newer
            }
        ),
        Ok(Transition::Completion {
            final_recovery: false
        })
    );
    // An epoch at its limit has no final recovery tail, and k no successor.
    let last = Tail {
        epoch: MAX,
        ..stale
    };
    assert_eq!(
        last.require_publications(1, true).unwrap_err().field,
        Field::Epoch
    );
    let last = Tail { k: MAX, ..stale };
    assert_eq!(
        last.require_publications(1, false).unwrap_err().field,
        Field::PublicationCount
    );
}

// The cursor and D1 ---------------------------------------------------------

type Change<'a> = &'a dyn Fn(&mut Block);

/// `1027` is the bitmap, one block past the ring `5 ..= 1026`.
#[test]
fn a_cursor_outside_the_ring_is_never_a_successor() {
    let c = ctx();
    let mut block = descriptor_at(5, 5, 0x1122_3344, 0, &[metadata(1027, 0x2bc2_aa2e)]);
    put64(&mut block, 8, 1027);
    reseal(&mut block);
    assert_eq!(stored(&block), 0x7949_11aa);
    dump("case_descriptor_1027", &block);
    let at = |position| Expected {
        position,
        sequence: 5,
        chain: 0x1122_3344,
        epoch: 0,
    };
    let error = |position| Error {
        structure: Structure::Descriptor,
        address: Some(position),
        index: None,
        field: Field::Position,
        problem: Problem::Range {
            min: 5,
            max: 1026,
            actual: position,
        },
    };
    let mut noise = block;
    noise[4000] ^= 1;
    for position in [0, 1, 2, 3, 4, 1027, 1028, 1029, 32_225, 32_226, MAX] {
        for bytes in [&block, &[0; 4096], &noise, &[0xff; 4096]] {
            assert_eq!(
                descriptor::classify(bytes, &at(position), &c).err(),
                Some(Refusal::InvalidPosition {
                    error: error(position)
                })
            );
            assert_eq!(
                Descriptor::decode(bytes, position, Generation::AtMost(MAX), &c).err(),
                Some(error(position))
            );
        }
        let header = Header {
            position,
            sequence: 5,
            chain: 0x1122_3344,
            data_check: false,
            data_count: 0,
            epoch: 0,
        };
        let mut out = [0xa5; 4096];
        assert_eq!(
            Descriptor::encode(&header, &[metadata(1027, 1)], &c, &mut out),
            Err(error(position))
        );
        assert_eq!(out, [0; 4096]);
    }
    // At a valid cursor the stored address is another matter: the block
    // fails its envelope there, an incomplete end.
    for position in [5, 1026] {
        assert!(matches!(
            descriptor::classify(&block, &at(position), &c),
            Ok(Successor::End(End::Incomplete(Error {
                structure: Structure::Envelope,
                field: Field::Address,
                problem: Problem::Expected { actual: 1027, expected },
                ..
            }))) if expected == position
        ));
        assert!(matches!(
            descriptor::classify(&[0; 4096], &at(position), &c),
            Ok(Successor::End(End::Empty))
        ));
    }
}

/// D1: a block that passes C2 and the whole envelope at a valid cursor and
/// then fails the body refuses, whatever epoch its bytes claim.
#[test]
fn a_sealed_descriptor_with_an_invalid_body_refuses() {
    let c = ctx();
    let expected = Expected {
        position: 7,
        sequence: 6,
        chain: C2_A,
        epoch: 0,
    };
    let two = descriptor_at(7, 6, C2_A, 0, &[metadata(1030, 1), metadata(1031, 2)]);
    let cases: [(Change<'_>, Option<u16>, Field, Problem); 12] = [
        (
            &|b| b[92] = 7,
            Some(0),
            Field::Kind,
            Problem::Unknown { value: 7 },
        ),
        (
            &|b| b[108] = 0,
            Some(1),
            Field::Kind,
            Problem::Unknown { value: 0 },
        ),
        (
            &|b| put64(b, 96, 1030),
            Some(1),
            Field::Home,
            Problem::Duplicate { value: 1030 },
        ),
        (
            &|b| put64(b, 96, 1028),
            Some(1),
            Field::Home,
            Problem::Unsupported { value: 1028 },
        ),
        (
            &|b| put64(b, 80, 5),
            Some(0),
            Field::Home,
            Problem::Unsupported { value: 5 },
        ),
        (
            // Raw data may not go to a bitmap block.
            &|b| {
                put64(b, 80, 1027);
                b[92] = 2;
            },
            Some(0),
            Field::Home,
            Problem::Unsupported { value: 1027 },
        ),
        (
            &|b| b[68] = 2,
            None,
            Field::DescriptorFlags,
            Problem::Unknown { value: 2 },
        ),
        (
            &|b| b[70] = 1,
            None,
            Field::DataCount,
            Problem::Expected {
                expected: 0,
                actual: 1,
            },
        ),
        (
            &|b| b[68] = 1,
            None,
            Field::DataCount,
            Problem::Range {
                min: 1,
                max: 256,
                actual: 0,
            },
        ),
        (
            &|b| b[109] = 1,
            Some(1),
            Field::Reserved,
            Problem::NonzeroReserved { offset: 109 },
        ),
        (
            &|b| b[112] = 1,
            None,
            Field::Reserved,
            Problem::NonzeroReserved { offset: 112 },
        ),
        (
            &|b| b[4091] = 0x80,
            None,
            Field::Reserved,
            Problem::NonzeroReserved { offset: 4091 },
        ),
    ];
    for (change, index, field, problem) in cases {
        let error = Error {
            structure: Structure::Descriptor,
            address: Some(7),
            index,
            field,
            problem,
        };
        let refusal = Refusal::InvalidBody { position: 7, error };
        let mut bad = two;
        change(&mut bad);
        // Unsealed, the same bytes fail C2: a recognizable incomplete end.
        assert!(matches!(
            descriptor::classify(&bad, &expected, &c),
            Ok(Successor::End(End::Incomplete(Error {
                field: Field::Checksum,
                ..
            })))
        ));
        for (epoch, sequence, chain) in [(0, 6, C2_A), (0, 6, 1), (0, 5, C2_A), (9, 6, C2_A)] {
            put64(&mut bad, 48, sequence);
            put32(&mut bad, 64, chain);
            put64(&mut bad, 72, epoch);
            reseal(&mut bad);
            for scan_epoch in [0, 1] {
                let expected = Expected {
                    epoch: scan_epoch,
                    ..expected
                };
                assert_eq!(
                    descriptor::classify(&bad, &expected, &c).err(),
                    Some(refusal),
                    "epoch {epoch} against {scan_epoch}, sequence {sequence}"
                );
            }
        }
        assert_eq!(
            Descriptor::decode(&bad, 7, Generation::AtMost(MAX), &c).err(),
            Some(error)
        );
        // The same bytes failing the envelope still end the scan.
        bad[37] = 1;
        reseal(&mut bad);
        assert!(matches!(
            descriptor::classify(&bad, &expected, &c),
            Ok(Successor::End(End::Incomplete(Error {
                field: Field::Flags,
                ..
            })))
        ));
    }
    // A valid earlier-epoch descriptor still retires.
    let later = Expected {
        epoch: 1,
        ..expected
    };
    assert!(matches!(
        descriptor::classify(&two, &later, &c),
        Ok(Successor::End(End::Retired { epoch: 0 }))
    ));
    // A data-check flag that the volume's features do not allow.
    let checked = fixtures::fixtures().successor;
    let mut unsupported = checked;
    unsupported[68] = 1;
    unsupported[70] = 1;
    reseal(&mut unsupported);
    assert!(descriptor::classify(&unsupported, &expected, &c).is_ok());
    assert!(matches!(
        descriptor::classify(&unsupported, &expected, &context(DIGESTS)),
        Err(Refusal::InvalidBody {
            position: 7,
            error: Error {
                field: Field::DescriptorFlags,
                problem: Problem::Unsupported { value: 1 },
                ..
            }
        })
    ));
}

// Kind-2 precedence ---------------------------------------------------------

const GOOD_DIGEST: u64 = 0x08d3_fc8d_7e6c_c0ec;
const DATA_C7: u32 = 0xed96_b643;

fn item(logical: u64, physical: u64) -> Item {
    Item {
        logical,
        physical,
        blocks: 1,
        state: State::Written,
        allocation_generation: 5,
        data_generation: 7,
    }
}

/// An inode leaf image at 1035 whose record maps these items.
fn leaf_image(items: &[(Item, u64)]) -> Block {
    let specs: Vec<_> = items
        .iter()
        .map(|(item, digest)| ItemSpec {
            item: *item,
            digests: std::slice::from_ref(digest),
        })
        .collect();
    let mut data_fork = [0; FORK];
    let used = InlineItems::pack(&specs, true, &mut data_fork).unwrap();
    let record = InodeRecord {
        number: 2,
        generation: 2,
        mode: mode::S_IFREG | 0o600,
        data_format: fork::EXTENTS,
        links: 1,
        size: 4096 * items.len() as u64,
        blocks: items.len() as u64,
        data_bytes: used as u16,
        fork: data_fork,
        ..InodeRecord::default()
    };
    let mut out = [0; 4096];
    InodeLeaf::encode(
        &envelope(Magic::Inode, 1035, 7),
        &[record],
        &tree(Magic::Inode, 0, 1035, Owner::Group, 7),
        &ctx(),
        &mut out,
    )
    .unwrap();
    out
}

fn check(entries: &[Entry], images: &[&Block]) -> (Block, Result<(), ImageError>) {
    let c = context(DIGESTS);
    let header = Header {
        position: 5,
        sequence: 7,
        chain: 0x1122_3344,
        data_check: false,
        data_count: 0,
        epoch: 1,
    };
    let mut block = [0; 4096];
    Descriptor::encode(&header, entries, &c, &mut block).unwrap();
    let d = Descriptor::decode(&block, 5, Generation::Exactly(7), &c).unwrap();
    (block, image::check_images(&d, images, &c))
}

fn unbound(entry: usize, home: u64, actual: u64) -> Result<(), ImageError> {
    Err(ImageError::Contradiction {
        entry,
        error: Error {
            structure: Structure::HybridBinding,
            address: Some(home),
            index: None,
            field: Field::Item,
            problem: Problem::Expected {
                expected: 1,
                actual,
            },
        },
    })
}

fn bad_digest(entry: usize, home: u64, stored: u64) -> Result<(), ImageError> {
    Err(ImageError::Failure {
        entry,
        error: Error {
            structure: Structure::DataDigest,
            address: Some(home),
            index: None,
            field: Field::Digest,
            problem: Problem::Recomputed {
                stored,
                computed: GOOD_DIGEST,
            },
        },
    })
}

/// The review's case: 1029 is bound with a wrong C8, and nothing binds 1030.
#[test]
fn image_failure_outranks_a_contradiction_in_both_orders() {
    let data = data();
    assert_eq!(crc(&data), DATA_C7);
    let (a, b) = (data_entry(1029, DATA_C7), data_entry(1030, DATA_C7));
    let bad = leaf_image(&[(item(0, 1029), GOOD_DIGEST ^ 1)]);
    assert_eq!(stored(&bad), 0xd418_fb8f);
    dump("case_kind2_bad_leaf", &bad);
    let leaf = metadata(1035, stored(&bad));
    let images = [&bad, &data, &data];
    let (first, result) = check(&[leaf, a, b], &images);
    assert_eq!(stored(&first), 0x6be2_ad1e);
    assert_eq!(result, bad_digest(1, 1029, GOOD_DIGEST ^ 1));
    let (second, result) = check(&[leaf, b, a], &images);
    assert_eq!(stored(&second), 0x0eac_f9bc);
    assert_eq!(result, bad_digest(2, 1029, GOOD_DIGEST ^ 1));
    dump("case_kind2_bad_bound_first", &first);
    dump("case_kind2_bad_unbound_first", &second);

    // With C8 repaired only the missing binding is left, in both orders.
    let good = leaf_image(&[(item(0, 1029), GOOD_DIGEST)]);
    dump("case_kind2_good_leaf", &good);
    let leaf = metadata(1035, stored(&good));
    let images = [&good, &data, &data];
    let (first, result) = check(&[leaf, a, b], &images);
    assert_eq!(result, unbound(2, 1030, 0));
    let (second, result) = check(&[leaf, b, a], &images);
    assert_eq!(result, unbound(1, 1030, 0));
    dump("case_kind2_good_bound_first", &first);
    dump("case_kind2_good_unbound_first", &second);

    // A missing image is step 1, before any C8 or binding, in both orders.
    for (leaf_block, order) in [
        (&bad, [a, b]),
        (&bad, [b, a]),
        (&good, [a, b]),
        (&good, [b, a]),
    ] {
        let entries = [metadata(1035, stored(leaf_block)), order[0], order[1]];
        let (_, result) = check(&entries, &[leaf_block, &data]);
        assert!(matches!(
            result,
            Err(ImageError::Failure {
                entry: 2,
                error: Error {
                    structure: Structure::Image,
                    field: Field::Count,
                    ..
                }
            })
        ));
        // So is a failed C7 of the unbound image.
        let mut torn = data;
        torn[9] ^= 4;
        let at = 1 + order.iter().position(|e| e.home == 1030).unwrap();
        let mut images = [leaf_block, &data, &data];
        images[at] = &torn;
        assert!(matches!(
            check(&entries, &images).1,
            Err(ImageError::Failure {
                entry,
                error: Error {
                    field: Field::ImageChecksum,
                    ..
                }
            }) if entry == at
        ));
    }
}

/// Every order of a leaf and three data images. The class of the outcome
/// depends only on the set.
#[test]
fn the_entry_order_never_changes_the_class() {
    const ORDERS: [[usize; 4]; 24] = [
        [0, 1, 2, 3],
        [0, 1, 3, 2],
        [0, 2, 1, 3],
        [0, 2, 3, 1],
        [0, 3, 1, 2],
        [0, 3, 2, 1],
        [1, 0, 2, 3],
        [1, 0, 3, 2],
        [1, 2, 0, 3],
        [1, 2, 3, 0],
        [1, 3, 0, 2],
        [1, 3, 2, 0],
        [2, 0, 1, 3],
        [2, 0, 3, 1],
        [2, 1, 0, 3],
        [2, 1, 3, 0],
        [2, 3, 0, 1],
        [2, 3, 1, 0],
        [3, 0, 1, 2],
        [3, 0, 2, 1],
        [3, 1, 0, 2],
        [3, 1, 2, 0],
        [3, 2, 0, 1],
        [3, 2, 1, 0],
    ];
    let data = data();
    // The digest of the data at 1031, logical block 1, from its own binding.
    let second = astrafs_core::format2::mapping::Binding {
        volume_id: VOLUME,
        group: 1,
        inode: 2,
        inode_generation: 2,
        logical: 1,
        physical: 1031,
        allocation_generation: 5,
    }
    .digest(&data);
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Class {
        Pass,
        Failure,
        Contradiction,
    }
    use Class::*;
    let one = item(0, 1029);
    let two = item(1, 1031);
    let twice = item(1, 1029);
    // The leaf's items, the homes of the three data images, and the class.
    // 1029 repeated in the items is a duplicate binding.
    let sets = [
        ([(one, GOOD_DIGEST), (two, second)], [1029, 1031], Pass),
        (
            [(one, GOOD_DIGEST), (two, second)],
            [1029, 1030],
            Contradiction,
        ),
        (
            [(one, GOOD_DIGEST), (two, second ^ 1)],
            [1031, 1030],
            Failure,
        ),
        (
            [(one, GOOD_DIGEST ^ 1), (two, second)],
            [1031, 1029],
            Failure,
        ),
        // Both items name 1029: no unique binding, so no C8 to judge.
        (
            [(one, GOOD_DIGEST ^ 1), (twice, 0)],
            [1029, 1040],
            Contradiction,
        ),
    ];
    for (items, homes, class) in sets {
        let leaf = leaf_image(&items);
        // A passing set has no third image to add, so pad with a bitmap.
        let bitmap = fixtures::bitmap(1500, 7);
        let entries = [
            metadata(1035, stored(&leaf)),
            data_entry(homes[0], DATA_C7),
            data_entry(homes[1], DATA_C7),
            metadata(1027, stored(&bitmap)),
        ];
        let images = [&leaf, &data, &data, &bitmap];
        for order in ORDERS {
            let result = check(&order.map(|i| entries[i]), &order.map(|i| images[i])).1;
            let got = match result {
                Ok(()) => Pass,
                Err(ImageError::Failure { .. }) => Failure,
                Err(ImageError::Contradiction { .. }) => Contradiction,
            };
            assert_eq!(got, class, "{homes:?} {order:?}: {result:?}");
        }
    }
}

#[test]
fn slots_are_named_by_parity() {
    assert_eq!(sealed(&BASE), tail(2, 5, 7, C2_A, 0, 0));
    assert_eq!(TailSlot::for_count(MAX), B);
}
