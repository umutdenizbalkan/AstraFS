// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![no_main]
#![forbid(unsafe_code)]

use astrafs_core::{
    Block,
    format2::{
        error::{Field, Problem},
        header::{
            self, CopiesError, CopyState, Decoded, Features, HeaderChoice, VolumeHeader, feature,
        },
        layout::{
            self, BITS_PER_BITMAP_BLOCK, Layout, MAX_GROUPS, MAX_VOLUME_BLOCKS,
            MAX_VOLUME_JOURNAL_BLOCKS, MIN_JOURNAL_BLOCKS, SUMMARY_ENTRIES_PER_BLOCK,
        },
    },
};
use astrafs_properties::{
    format2::{
        DATA_CHECK, DIGESTS, Fields, PLAIN, block_of, mutate, past_checksum, refused, round_trip,
    },
    seal,
};
use libfuzzer_sys::fuzz_target;

fn decode(block: &Block, copy: u64) -> Option<Decoded> {
    round_trip(block, VolumeHeader::decode(block, copy), copy, |d, out| {
        d.header.encode(copy, out).map(|_| ())
    })
}

/// Copy comparison agrees with each copy's own classification and names
/// the first differing byte outside the copy address and the checksum.
fn compare(copy0: &Block, copy1: &Block) {
    use CopyState::{Damaged, Invalid, Valid};
    let differs = (0..72).chain(80..4092).find(|&i| copy0[i] != copy1[i]);
    let a = header::classify_copy(copy0, 0);
    let b = header::classify_copy(copy1, 1);
    match (header::select_copies(copy0, copy1), a, b) {
        // A checksummed copy of another version, and nothing of this one.
        (Err(CopiesError::OtherVersion { found }), a, b) => {
            let named = |state: &CopyState| match state {
                Damaged(_) => None,
                Invalid(e) if e.field == Field::Version => Some(e.problem),
                state => panic!("{state:?} beside version {found}"),
            };
            let (a, b) = (named(&a), named(&b));
            let expected = (header::VERSION.into(), found.into());
            assert!(
                matches!(a.or(b), Some(Problem::Expected { expected: e, actual }) if (e, actual) == expected)
            );
        }
        (Err(CopiesError::Invalid(e)), Invalid(x), other) => {
            assert_eq!(e, x);
            assert!(e.field != Field::Version || !matches!(other, Damaged(_)));
        }
        (Err(CopiesError::Invalid(e)), _, Invalid(y)) => assert_eq!(e, y),
        (Err(CopiesError::NoValidCopy(damage)), Damaged(x), Damaged(y)) => {
            assert_eq!(damage, [x, y]);
        }
        (
            Ok(HeaderChoice::Degraded {
                copy,
                decoded,
                other,
            }),
            Valid(d),
            Damaged(y),
        ) => {
            assert_eq!((copy, decoded, other), (0, d, y));
        }
        (
            Ok(HeaderChoice::Degraded {
                copy,
                decoded,
                other,
            }),
            Damaged(x),
            Valid(d),
        ) => {
            assert_eq!((copy, decoded, other), (1, d, x));
        }
        (Ok(HeaderChoice::Both(decoded)), Valid(x), Valid(y)) => {
            assert_eq!(differs, None);
            assert_eq!((decoded, x), (y, y));
        }
        (Err(CopiesError::Contradictory { offset }), Valid(_), Valid(_)) => {
            assert_eq!(differs, Some(usize::from(offset)));
        }
        (result, a, b) => panic!("{result:?} from {a:?} and {b:?}"),
    }
}

/// Groups tile `[2, B)` in order, each holds its regions and 64 dynamic
/// blocks, and sizes differ by at most one.
fn tiles(layout: &Layout) {
    let mut start = layout::FIRST_GROUP_BLOCK;
    let (mut least, mut most) = (u64::MAX, 0);
    for i in 0..layout.groups() {
        let g = layout.group(i).expect("every group of a valid layout");
        assert_eq!((g.id(), g.start()), (i + 1, start));
        assert_eq!(
            g.bitmap_start(),
            g.start() + 1 + u64::from(layout.journal())
        );
        assert_eq!(g.summary_start(), g.bitmap_start() + g.bitmap_blocks());
        assert_eq!(g.data_start(), g.summary_start() + g.summary_blocks());
        assert!(g.data_start() + layout::MIN_DYNAMIC_BLOCKS <= g.end());
        assert!(g.bitmap_blocks() * BITS_PER_BITMAP_BLOCK >= g.size());
        assert!(g.summary_blocks() * SUMMARY_ENTRIES_PER_BLOCK >= g.bitmap_blocks());
        least = least.min(g.size());
        most = most.max(g.size());
        start = g.end();
    }
    assert_eq!(start, layout.blocks());
    assert!(most - least <= 1);
    assert_eq!(layout.group(layout.groups()), None);
}

fn features(f: &mut Fields<'_>) -> Features {
    let mut features = match f.u8() % 8 {
        0 => PLAIN,
        1 => DIGESTS,
        2 | 3 => DATA_CHECK,
        4 => Features {
            incompat: feature::DATA_CHECK,
            ..PLAIN
        },
        5 => Features {
            incompat: f.u64() & feature::KNOWN_INCOMPAT,
            ..PLAIN
        },
        6 => Features {
            incompat: DATA_CHECK.incompat | 1 << (f.u8() % 64),
            ..PLAIN
        },
        _ => Features {
            incompat: f.u64(),
            ..PLAIN
        },
    };
    if f.u8().is_multiple_of(4) {
        features.compat = f.u64();
        features.ro_compat = f.u64() >> (f.u8() % 64);
    }
    features
}

fn structured(f: &mut Fields<'_>) -> VolumeHeader {
    let groups = match f.u8() % 8 {
        0 => f.u32() % (MAX_GROUPS + 2),
        1 => MAX_GROUPS,
        _ => 1 + u32::from(f.u8() % 4),
    };
    let most = (MAX_VOLUME_JOURNAL_BLOCKS / u64::from(groups.max(1))).max(512);
    let journal = f.edge(MIN_JOURNAL_BLOCKS.into(), most) as u32;
    let floor = layout::minimum_group_size(journal.clamp(512, 65_536)) * u64::from(groups) + 2;
    let blocks = match f.u8() % 4 {
        0 => f.edge(floor, MAX_VOLUME_BLOCKS),
        1 => floor - 1 + u64::from(f.u8() % 4),
        _ => floor + f.u64() % (1 << 20),
    };
    let mut volume_id = f.bytes::<16>();
    if !f.u8().is_multiple_of(8) {
        volume_id[0] |= 1;
    }
    let generation = f.edge(1, u64::MAX);
    let features = features(f);
    let hash_key = f.bytes();
    let mut label = [0; 64];
    let length = usize::from(f.u8() % 65);
    for byte in &mut label[..length] {
        *byte = f.u8().max(1);
    }
    if f.u8().is_multiple_of(16) {
        label[63] = 1;
    }
    VolumeHeader {
        blocks,
        volume_id,
        generation,
        features,
        groups,
        journal,
        hash_key,
        label,
    }
}

fuzz_target!(|input: &[u8]| {
    // Arbitrary bytes as read, then with C1 restored to reach the fields.
    let mut raw = block_of(input);
    let copy = u64::from(input.first().copied().unwrap_or(0) % 3);
    decode(&raw, copy);
    seal(&mut raw);
    let result = VolumeHeader::decode(&raw, copy);
    past_checksum(&result);
    round_trip(&raw, result, copy, |d, out| {
        d.header.encode(copy, out).map(|_| ())
    });
    compare(&raw, &raw);

    // A structured header: valid when its geometry and features are.
    let mut f = Fields::new(input.get(1..).unwrap_or(&[]));
    let header = structured(&mut f);
    let mut copy0 = [0; 4096];
    let decoded = match header.encode(0, &mut copy0) {
        Ok(decoded) => decoded,
        Err(e) => {
            refused(&copy0);
            assert_eq!(e.address, Some(0));
            return;
        }
    };
    assert_eq!(VolumeHeader::decode(&copy0, 0), Ok(decoded));
    assert_eq!(
        Layout::new(header.blocks, header.groups, header.journal),
        Ok(decoded.layout)
    );
    tiles(&decoded.layout);
    let device = f.u64();
    assert_eq!(
        decoded.check_device(device).is_ok(),
        header.blocks <= device
    );
    let address = f.u64() % (header.blocks + 1);
    match decoded.layout.group_of(address) {
        Some(group) => assert!(group.contains(address)),
        None => assert!(address < 2 || address >= header.blocks),
    }
    let mut copy1 = [0; 4096];
    assert_eq!(header.encode(1, &mut copy1), Ok(decoded));
    compare(&copy0, &copy1);

    // A mutated copy, with C1 restored or not, against a valid one.
    let mut other = mutate(&copy1, &mut f);
    if f.u8() & 1 == 1 {
        seal(&mut other);
    }
    decode(&other, 1);
    compare(&copy0, &other);
    compare(&other, &copy1);
});
