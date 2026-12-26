// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The matrix in parts that can run next to each other.

use crate::{
    bench::{MODES, Mode},
    matrix::{Depth, LONG, SHORT, cases, crash},
};

const PARTS: usize = 4;

fn run(mode: Mode, part: usize, depth: &Depth) {
    for (i, case) in cases(mode).iter().enumerate() {
        if i % PARTS == part {
            crash(case, mode, depth, 0x2c60_0001 + i as u64);
        }
    }
}

macro_rules! parts {
    ($($short:ident $long:ident $mode:literal $part:literal,)*) => { $(
        #[test]
        fn $short() {
            run(MODES[$mode], $part, &SHORT);
        }

        #[test]
        #[ignore = "the long matrix has a job of its own"]
        fn $long() {
            run(MODES[$mode], $part, &LONG);
        }
    )* };
}

parts! {
    plain_0 long_plain_0 0 0,
    plain_1 long_plain_1 0 1,
    plain_2 long_plain_2 0 2,
    plain_3 long_plain_3 0 3,
    digests_0 long_digests_0 1 0,
    digests_1 long_digests_1 1 1,
    digests_2 long_digests_2 1 2,
    digests_3 long_digests_3 1 3,
    data_check_0 long_data_check_0 2 0,
    data_check_1 long_data_check_1 2 1,
    data_check_2 long_data_check_2 2 2,
    data_check_3 long_data_check_3 2 3,
}
