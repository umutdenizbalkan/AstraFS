// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        Context, Field,
        envelope::{self, Expect, Generation, Magic, MagicRule, Owner, Position},
        inode::{FORK, InodeLeaf, InodeRecord, fork, mode},
        journal::{
            descriptor::{
                self, DataBudget, Descriptor, End, Entry, Expected, Header, Kind, MAX_IMAGES,
                Refusal, Successor,
            },
            image::{self, DataBlock, ImageError},
            tail::{self, SlotState, Tail, TailSelection, Transition},
        },
        layout::TailSlot,
        mapping::{Binding, InlineItems, Item, ItemSpec, State},
    },
};
use astrafs_properties::format2::{
    Fields, block_of, context, crc32c, dynamic, envelope, mutate, refused, reseal, reseal_records,
    round_trip,
};
use libfuzzer_sys::fuzz_target;

// Tail pairs ----------------------------------------------------------------

/// Tail selection agrees with each slot's own state and with the pair rule.
/// A valid slot is canonical.
fn select(a: &Block, b: &Block, context: &Context) -> TailSelection {
    for (block, slot) in [(a, TailSlot::A), (b, TailSlot::B)] {
        let address = context.group.tail_address(slot);
        round_trip(
            block,
            Tail::decode(block, slot, context),
            address,
            |t, out| t.encode(context, out),
        );
    }
    let sa = tail::classify_slot(a, TailSlot::A, context);
    let sb = tail::classify_slot(b, TailSlot::B, context);
    let selection = tail::select_tail(a, b, context);
    let valid = |s: &SlotState| matches!(s, SlotState::Valid(_));
    match (selection, sa, sb) {
        (TailSelection::Unformatted, SlotState::Blank, SlotState::Blank) => {}
        (TailSelection::Sole { tail, other }, SlotState::Valid(t), o)
        | (TailSelection::Sole { tail, other }, o, SlotState::Valid(t)) => {
            assert!(!valid(&o));
            assert_eq!((tail, other), (t, o));
        }
        (TailSelection::NoValidSlot { a, b }, x, y) => {
            assert!(!valid(&x) && !valid(&y));
            assert_ne!((x, y), (SlotState::Blank, SlotState::Blank));
            assert_eq!((a, b), (x, y));
        }
        (
            TailSelection::Pair {
                selected,
                stale,
                transition,
            },
            SlotState::Valid(x),
            SlotState::Valid(y),
        ) => {
            assert!(selected.k > stale.k && [x, y].contains(&selected) && [x, y].contains(&stale));
            assert_eq!(tail::check_pair(&stale, &selected), Ok(transition));
        }
        (
            TailSelection::Contradictory {
                selected,
                stale,
                reason,
            },
            SlotState::Valid(x),
            SlotState::Valid(y),
        ) => {
            assert!(selected.k > stale.k && [x, y].contains(&selected) && [x, y].contains(&stale));
            assert_eq!(tail::check_pair(&stale, &selected), Err(reason));
        }
        (selection, a, b) => panic!("{selection:?} from {a:?} and {b:?}"),
    }
    selection
}

fn put(tail: &Tail, context: &Context, slots: &mut [Block; 2]) -> bool {
    let mut out = [0; 4096];
    match tail.encode(context, &mut out) {
        Ok(()) => {
            slots[usize::from(tail.slot() == TailSlot::B)] = out;
            true
        }
        Err(e) => {
            refused(&out);
            assert_eq!(e.address, Some(context.group.tail_address(tail.slot())));
            false
        }
    }
}

/// A stale tail and its successor by one of the three permitted
/// transitions, or an arbitrary successor; sometimes with one checked field
/// off. Both valid gives exactly the intended outcome.
fn pairs(f: &mut Fields<'_>, context: &Context) {
    let group = context.group;
    let (first, last) = (
        group.ring_start(),
        group.ring_start() + group.ring_len() - 1,
    );
    let limit = |c: u64| group.floor_limit(c).unwrap_or(u64::MAX);
    let c = f.edge(1, 1 << 40);
    let floor = if f.u8() & 1 == 0 {
        0
    } else {
        f.edge(c.saturating_add(1), limit(c))
    };
    let stale = Tail {
        k: f.edge(1, 1 << 40),
        c,
        next: f.edge(first, last),
        chain: if c == 1 { 0 } else { f.u32() },
        flags: u32::from(f.u8() % 3),
        epoch: f.edge(0, 1 << 40),
        floor,
    };
    let mut newer = Tail {
        k: stale.k.wrapping_add(1),
        ..stale
    };
    let intended = match f.u8() % 4 {
        0 => {
            newer.floor = f.edge(stale.floor.max(c).saturating_add(1), limit(c));
            (newer.floor > stale.floor).then_some(Transition::FloorRecord)
        }
        1 => {
            let final_recovery = f.u8() & 1 == 1;
            newer.c = stale.floor;
            newer.next = f.edge(first, last);
            newer.chain = f.u32();
            newer.floor = 0;
            newer.epoch = stale.epoch.wrapping_add(final_recovery.into());
            (stale.floor != 0 && newer.epoch >= stale.epoch)
                .then_some(Transition::Completion { final_recovery })
        }
        2 => {
            newer.floor = 0;
            newer.epoch = stale.epoch.wrapping_add(1);
            (stale.floor == 0 && newer.epoch > stale.epoch)
                .then_some(Transition::RecoveryWithoutInstallation)
        }
        _ => {
            newer = Tail {
                k: f.edge(1, u64::MAX),
                c: f.edge(1, u64::MAX),
                next: f.edge(first, last),
                chain: f.u32(),
                flags: f.u32() % 4,
                epoch: f.u64(),
                floor: f.edge(0, u64::MAX),
            };
            None
        }
    };
    // One checked field off. Completion leaves next and chain free.
    let off = match (intended, f.u8() % 8) {
        (None, _) => None,
        (Some(_), 0) => {
            newer.c = newer.c.wrapping_add(1 + u64::from(f.u8() % 4));
            Some(Field::Generation)
        }
        (Some(t), 1) => {
            newer.next = if newer.next == last {
                first
            } else {
                newer.next + 1
            };
            (!matches!(t, Transition::Completion { .. })).then_some(Field::NextPosition)
        }
        (Some(t), 2) => {
            newer.chain ^= 1 << (f.u8() % 32);
            (!matches!(t, Transition::Completion { .. })).then_some(Field::Chain)
        }
        (Some(t), 3) => {
            // A completion may advance the epoch by one, so step by two.
            newer.epoch = match t {
                Transition::Completion { .. } => stale.epoch.wrapping_add(2),
                _ => newer.epoch.wrapping_add(1),
            };
            Some(Field::Epoch)
        }
        (Some(_), 4) => {
            newer.flags ^= 1;
            Some(Field::TailFlags)
        }
        _ => None,
    };
    let mut slots = [[0; 4096]; 2];
    let written = [
        put(&stale, context, &mut slots),
        put(&newer, context, &mut slots),
    ];
    let selection = select(&slots[0], &slots[1], context);
    if let (Some(transition), [true, true]) = (intended, written) {
        match (selection, off) {
            (TailSelection::Pair { transition: t, .. }, None) => assert_eq!(t, transition),
            (TailSelection::Contradictory { reason, .. }, Some(field)) => {
                assert_eq!(reason.error.field, field);
            }
            (selection, off) => panic!("{selection:?} for {transition:?} with {off:?} off"),
        }
    }

    // Counters never wrap before recovery's fence.
    let publications = f.edge(0, 4);
    let advances = f.u8() & 1 == 1;
    let fits = stale.k.checked_add(publications).is_some()
        && (!advances || stale.epoch.checked_add(1).is_some());
    assert_eq!(
        stale.require_publications(publications, advances).is_ok(),
        fits
    );

    // A damaged or resealed slot of the pair.
    let i = usize::from(f.u8() & 1);
    slots[i] = mutate(&slots[i], f);
    if f.u8() & 1 == 1 {
        reseal(&mut slots[i]);
    }
    select(&slots[0], &slots[1], context);
}

// Descriptors ---------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Want {
    End(End),
    Valid(Header),
    Refused(Refusal),
}

/// Classification agrees with a model of the format's order: blank, the
/// envelope, the body, then epoch, sequence and chain.
fn judge(block: &Block, expected: &Expected, context: &Context) {
    let want = Expect::group(
        Magic::Descriptor,
        expected.position,
        Generation::AtMost(u64::MAX),
    );
    let model = if block.iter().all(|&b| b == 0) {
        Want::End(End::Empty)
    } else {
        match envelope::check(block, &want, context) {
            Err(e) => Want::End(End::Incomplete(e)),
            Ok(env) => match Descriptor::check_body(block, &env, context) {
                Err(e) => Want::End(End::BodyInvalid(e)),
                Ok(d) => {
                    let h = d.header;
                    if h.epoch < expected.epoch {
                        Want::End(End::Retired { epoch: h.epoch })
                    } else if h.epoch > expected.epoch {
                        Want::Refused(Refusal::FutureEpoch {
                            position: expected.position,
                            expected: expected.epoch,
                            actual: h.epoch,
                        })
                    } else if h.sequence < expected.sequence {
                        Want::End(End::EarlierLap {
                            sequence: h.sequence,
                        })
                    } else if h.sequence > expected.sequence {
                        Want::End(End::LargerSequence {
                            sequence: h.sequence,
                        })
                    } else if h.chain != expected.chain {
                        Want::Refused(Refusal::ChainConflict {
                            position: expected.position,
                            sequence: h.sequence,
                            expected: expected.chain,
                            stored: h.chain,
                        })
                    } else {
                        Want::Valid(h)
                    }
                }
            },
        }
    };
    let outcome = match descriptor::classify(block, expected, context) {
        Ok(Successor::Valid(d)) => Want::Valid(d.header),
        Ok(Successor::End(end)) => Want::End(end),
        Err(refusal) => Want::Refused(refusal),
    };
    assert_eq!(outcome, model);
}

fn decode(block: &Block, position: u64, generation: Generation, context: &Context) {
    let result = Descriptor::decode(block, position, generation, context).map(|d| {
        let entries: Vec<Entry> = (0..d.len()).filter_map(|i| d.entry(i)).collect();
        (d.header, entries)
    });
    round_trip(block, result, position, |(header, entries), out| {
        Descriptor::encode(header, entries, context, out)
    });
}

fn descriptors(f: &mut Fields<'_>, context: &Context) {
    let group = context.group;
    let (first, last) = (
        group.ring_start(),
        group.ring_start() + group.ring_len() - 1,
    );
    let flagged = f.u8();
    let data_check = (context.features.data_check() && flagged & 1 == 1) || flagged % 32 == 2;
    let header = Header {
        position: f.edge(first, last),
        sequence: f.edge(1, u64::MAX),
        chain: f.u32(),
        data_check,
        data_count: match (data_check, f.u8() % 16) {
            (true, _) => f.edge(1, 256) as u16,
            (false, 0) => 1,
            (false, _) => 0,
        },
        epoch: f.edge(1, u64::MAX - 1),
    };
    let mut entries: Vec<Entry> = Vec::new();
    for _ in 0..=usize::from(f.u8()) % (MAX_IMAGES + 1) {
        let kind = if f.u8().is_multiple_of(4) {
            Kind::Data
        } else {
            Kind::Metadata
        };
        let home = match f.u8() % 8 {
            0 => group.start(),
            1 => group.bitmap_start() + f.u64() % group.bitmap_blocks(),
            2 => f.u64(),
            _ => dynamic(f, context),
        };
        if entries.iter().all(|e| e.home != home) {
            entries.push(Entry {
                home,
                checksum: f.u32(),
                kind,
            });
        }
    }
    let mut seed = [0; 4096];
    if let Err(e) = Descriptor::encode(&header, &entries, context, &mut seed) {
        refused(&seed);
        if entries.len() <= MAX_IMAGES {
            assert_eq!(e.address, Some(header.position));
        }
        return;
    }
    decode(
        &seed,
        header.position,
        Generation::Exactly(header.sequence),
        context,
    );
    let d = Descriptor::decode(
        &seed,
        header.position,
        Generation::AtMost(u64::MAX),
        context,
    )
    .expect("the seed");
    let mut budget = DataBudget::new(context);
    let fits = u64::from(header.data_count) <= group.ring_len();
    assert_eq!(budget.admit(&d).is_ok(), fits);
    assert_eq!(
        budget.used(),
        if fits { header.data_count.into() } else { 0 }
    );

    // Each expectation the scan can hold at this position.
    let exact = Expected {
        position: header.position,
        sequence: header.sequence,
        chain: header.chain,
        epoch: header.epoch,
    };
    let other_chain = header.chain ^ (1 | f.u32());
    let case = match f.u8() % 6 {
        0 => Some((exact, Want::Valid(header))),
        1 => header.epoch.checked_add(1).map(|epoch| {
            let retired = End::Retired {
                epoch: header.epoch,
            };
            (Expected { epoch, ..exact }, Want::End(retired))
        }),
        2 => header.epoch.checked_sub(1).map(|epoch| {
            let refusal = Refusal::FutureEpoch {
                position: header.position,
                expected: epoch,
                actual: header.epoch,
            };
            (Expected { epoch, ..exact }, Want::Refused(refusal))
        }),
        3 => header.sequence.checked_add(1).map(|sequence| {
            let lap = End::EarlierLap {
                sequence: header.sequence,
            };
            (Expected { sequence, ..exact }, Want::End(lap))
        }),
        4 => header.sequence.checked_sub(1).map(|sequence| {
            let larger = End::LargerSequence {
                sequence: header.sequence,
            };
            (Expected { sequence, ..exact }, Want::End(larger))
        }),
        _ => {
            let refusal = Refusal::ChainConflict {
                position: header.position,
                sequence: header.sequence,
                expected: other_chain,
                stored: header.chain,
            };
            let expected = Expected {
                chain: other_chain,
                ..exact
            };
            Some((expected, Want::Refused(refusal)))
        }
    };
    let Some((expected, outcome)) = case else {
        return;
    };
    judge(&seed, &expected, context);
    let got = match descriptor::classify(&seed, &expected, context) {
        Ok(Successor::Valid(d)) => Want::Valid(d.header),
        Ok(Successor::End(end)) => Want::End(end),
        Err(refusal) => Want::Refused(refusal),
    };
    assert_eq!(got, outcome);

    // Mutations of the valid descriptor, resealed or not, and a blank slot.
    let mut block = mutate(&seed, f);
    if f.u8() & 1 == 1 {
        reseal(&mut block);
    }
    decode(
        &block,
        header.position,
        Generation::AtMost(u64::MAX),
        context,
    );
    judge(&block, &expected, context);
    judge(&[0; 4096], &expected, context);
}

// Transactions --------------------------------------------------------------

/// One inode leaf image holding a regular file whose inline item was
/// written by this transaction, and optionally the raw images of its data
/// blocks (the hybrid policy, kind 2).
fn transactions(f: &mut Fields<'_>, context: &Context, raw: &Block) {
    let group = context.group;
    let integrity = context.features.integrity();
    let sequence = f.within(2, 1 << 40);
    let home = dynamic(f, context);
    let blocks = 1 + u32::from(f.u8() % 4);
    let n = u64::from(blocks);
    let room = group.end() - group.data_start() - n;
    let mut physical = group.data_start() + f.u64() % (room + 1);
    if (physical..physical + n).contains(&home) {
        physical = if home + 1 + n <= group.end() {
            home + 1
        } else {
            home - n
        };
    }
    let data: Vec<Block> = (0..blocks)
        .map(|j| {
            let mut d = *raw;
            d[0] ^= j as u8;
            d
        })
        .collect();
    let (inode, inode_generation) = (2 + f.u64() % 1_000, 1 + u64::from(f.u32()));
    let item = Item {
        logical: f.u64() % (1 << 40),
        physical,
        blocks,
        state: State::Written,
        allocation_generation: f.within(1, sequence),
        data_generation: sequence,
    };
    let digests: Vec<u64> = if integrity {
        (0..blocks)
            .map(|j| {
                let binding = Binding::for_item(context, inode, inode_generation, &item, j);
                binding.expect("a binding").digest(&data[j as usize])
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut fork = [0; FORK];
    let spec = [ItemSpec {
        item,
        digests: &digests,
    }];
    let used = InlineItems::encode(&spec, integrity, &mut fork).expect("up to four blocks fit");
    let record = InodeRecord {
        number: inode,
        generation: inode_generation,
        mode: mode::S_IFREG | 0o644,
        data_format: fork::EXTENTS,
        links: 1,
        size: 4096 * (item.logical + n),
        blocks: n,
        data_bytes: used as u16,
        fork,
        ..InodeRecord::default()
    };
    let leaf = Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address: home,
        owner: Owner::Group,
        generation: Generation::Exactly(sequence),
        position: Position::Unknown,
    };
    let mut image = [0; 4096];
    let header = envelope(Magic::Inode, home, sequence, context);
    InodeLeaf::encode(&header, &[record], &leaf, context, &mut image).expect("the image");

    let hybrid = f.u8() & 1 == 1;
    let mut entries = vec![Entry {
        home,
        checksum: envelope::canonical(&image),
        kind: Kind::Metadata,
    }];
    if hybrid {
        for j in 0..blocks {
            entries.push(Entry {
                home: physical + u64::from(j),
                checksum: crc32c(&data[j as usize]),
                kind: Kind::Data,
            });
        }
    }
    let data_check = context.features.data_check();
    let header = Header {
        position: group.ring_start() + f.u64() % group.ring_len(),
        sequence,
        chain: f.u32(),
        data_check,
        data_count: if data_check { blocks as u16 } else { 0 },
        epoch: f.u64(),
    };
    let mut images: Vec<&Block> = vec![&image];
    if hybrid {
        images.extend(data.iter());
    }
    let check = |entries: &[Entry], images: &[&Block]| {
        let mut block = [0; 4096];
        Descriptor::encode(&header, entries, context, &mut block).expect("the descriptor");
        let d = Descriptor::decode(
            &block,
            header.position,
            Generation::Exactly(sequence),
            context,
        )
        .expect("the descriptor");
        let result = image::check_images(&d, images, context);
        let mut found = [DataBlock::default(); 4];
        let blocks = result
            .is_ok()
            .then(|| image::data_check_blocks(&d, images, context, &mut found));
        (result, blocks, found)
    };

    // The complete set passes, and a data-check transaction lists every
    // new block, each verifying against its data. Kind 2 without INTEGRITY
    // contradicts the transaction's binding.
    let first_data = entries.iter().position(|e| e.kind == Kind::Data);
    let (result, listed, found) = check(&entries, &images);
    match (first_data, integrity) {
        (Some(entry), false) => assert!(matches!(
            result,
            Err(ImageError::Contradiction { entry: e, .. }) if e == entry
        )),
        _ => assert_eq!(result, Ok(())),
    }
    if result.is_ok() {
        assert_eq!(
            listed,
            Some(Ok(if data_check { blocks as usize } else { 0 }))
        );
        for (j, block) in found.iter().take(listed.unwrap().unwrap()).enumerate() {
            assert_eq!(block.physical, physical + j as u64);
            assert_eq!(block.verify(context, &data[j]), Ok(()));
        }
    }

    // A missing image is an image failure.
    let last = images.len() - 1;
    assert!(matches!(
        check(&entries, &images[..last]).0,
        Err(ImageError::Failure { entry, .. }) if entry == last
    ));

    // One flipped bit in a raw data image fails its C7.
    if hybrid {
        let j = usize::from(f.u8()) % data.len();
        let mut flipped = data[j];
        flipped[usize::from(f.u16()) % 4096] ^= 1 << (f.u8() % 8);
        let mut changed = images.clone();
        changed[1 + j] = &flipped;
        assert!(matches!(
            check(&entries, &changed).0,
            Err(ImageError::Failure { entry, .. }) if entry == 1 + j
        ));
    }

    // C7 alone never binds: a raw image of a block that no written item of
    // this transaction maps contradicts the set.
    let mut stray = group.data_start() + f.u64() % (group.end() - group.data_start());
    while stray == home || (physical..physical + n).contains(&stray) {
        stray = if stray + 1 < group.end() {
            stray + 1
        } else {
            group.data_start()
        };
    }
    let mut more = entries.clone();
    more.push(Entry {
        home: stray,
        checksum: crc32c(raw),
        kind: Kind::Data,
    });
    let mut with_stray = images.clone();
    with_stray.push(raw);
    let contradicting = if integrity {
        more.len() - 1
    } else {
        first_data.unwrap_or(more.len() - 1)
    };
    match check(&more, &with_stray).0 {
        Err(ImageError::Contradiction { entry, error }) => {
            assert_eq!(entry, contradicting);
            assert_eq!(error.address, Some(more[entry].home));
        }
        other => panic!("a stray raw image gave {other:?}"),
    }

    // A changed leaf image, resealed with its entry updated or not. Images
    // are judged before any binding, so a failing leaf image is reported
    // as entry 0 whatever the binding would say.
    let mut changed = mutate(&image, f);
    if f.u8() & 1 == 1 {
        reseal_records(&mut changed);
        entries[0].checksum = envelope::canonical(&changed);
    }
    let alone = image::check_metadata_image(&entries[0], &changed, sequence, context);
    let mut changed_images = images.clone();
    changed_images[0] = &changed;
    match (alone, check(&entries, &changed_images).0) {
        (Err(e), Err(ImageError::Failure { entry: 0, error })) => assert_eq!(e, error),
        (Err(e), result) => panic!("a failing image {e} gave {result:?}"),
        (
            Ok(_),
            Err(ImageError::Failure { entry, .. } | ImageError::Contradiction { entry, .. }),
        ) => {
            assert!(entry >= 1);
        }
        (Ok(_), Ok(())) => {}
    }
}

fuzz_target!(|input: &[u8]| {
    let mut f = Fields::new(input);
    let context = context(&mut f);

    // Arbitrary bytes as tails, descriptors and expectations.
    let raw = block_of(input);
    let mut resealed = raw;
    reseal(&mut resealed);
    select(&raw, &resealed, &context);
    select(&resealed, &resealed, &context);
    let expected = Expected {
        position: f.u64(),
        sequence: f.u64(),
        chain: f.u32(),
        epoch: f.u64(),
    };
    for block in [&raw, &resealed] {
        judge(block, &expected, &context);
        decode(
            block,
            expected.position,
            Generation::AtMost(u64::MAX),
            &context,
        );
    }

    pairs(&mut f, &context);
    descriptors(&mut f, &context);
    transactions(&mut f, &context, &raw);
});
