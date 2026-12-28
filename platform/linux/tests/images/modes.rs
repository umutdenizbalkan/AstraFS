// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The integrity modes of format 2 at both front ends. The headers are read here as raw
//! bytes, with a CRC32C of this file.

use super::*;
use std::process::Output;

const OPT_IN: &str = "--experimental-format2";
const OFF: &str = "--no-integrity";
const DIGESTS: &str = "--experimental-digests";
const DATA_CHECK: &str = "--experimental-data-check";

/// Incompatible feature bits.
const INTEGRITY: u64 = 1;
const DATA_CHECK_BIT: u64 = 1 << 4;
const XXH64: u64 = 1 << 5;

/// CRC32C, one bit at a time.
fn crc(bytes: &[u8]) -> u32 {
    let step = |crc: u32, byte: &u8| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(crc & 1))
        })
    };
    !bytes.iter().fold(!0, step)
}

/// `astrafs format` or the helper, and its exit code for wrong usage.
fn command(helper: bool, path: &Path, options: &[&str]) -> Command {
    let mut command = Command::new(if helper { helpers::MKFS } else { cli::PRIMARY });
    if helper {
        command.args(options).arg("--").arg(path).arg("2000");
    } else {
        command.arg("format").arg(path).arg("2000").args(options);
    }
    command
}

fn run(helper: bool, path: &Path, options: &[&str]) -> Output {
    command(helper, path, options).output().unwrap()
}

/// Both copies of the header hold exactly the bits and the algorithm of the mode.
fn header(path: &Path, bits: u64, algorithm: u8) {
    let bytes = fs::read(path).unwrap();
    assert_eq!(bytes.len(), 2_000 * B);
    for (copy, block) in bytes.chunks(B).take(2).enumerate() {
        let word = |at: usize| u64::from_le_bytes(block[at..at + 8].try_into().unwrap());
        assert_eq!(&block[..8], b"ASTRAFS\0");
        assert_eq!(block[8..12], 2u32.to_le_bytes());
        assert_eq!((word(48), word(56), word(64)), (0, 0, bits), "copy {copy}");
        assert_eq!(word(72), copy as u64);
        assert_eq!((block[104], block[105]), (1, algorithm), "copy {copy}");
        assert_eq!(block[4092..], crc(&block[..4092]).to_le_bytes());
    }
}

#[test]
fn each_mode_has_its_header() {
    assert_eq!(crc(b"123456789"), 0xe306_9283);
    let dir = tempdir().unwrap();
    let cases: [(&[&str], u64, u8); 7] = [
        (&[], 0, 0),
        (&[OFF], 0, 0),
        (&[OFF, "--groups", "1", "--journal", "512"], 0, 0),
        (&["--journal", "512", OFF], 0, 0),
        (&[DIGESTS], INTEGRITY | XXH64, 2),
        (&["--journal", "512", DIGESTS], INTEGRITY | XXH64, 2),
        (&[DATA_CHECK], INTEGRITY | XXH64 | DATA_CHECK_BIT, 2),
    ];
    for helper in [false, true] {
        for (i, (options, bits, algorithm)) in cases.iter().enumerate() {
            let path = dir.path().join(format!("{helper}{i}"));
            let mut all = vec![OPT_IN];
            all.extend(*options);
            let out = run(helper, &path, &all);
            assert!(out.status.success(), "{all:?} {out:?}");
            header(&path, *bits, *algorithm);
        }
    }
}

/// A refusal comes before the target is opened: a new path stays free, and an old file,
/// here one that a format would refuse later, gets the message about usage.
#[test]
fn contradictions_are_refused_before_the_image() {
    let dir = tempdir().unwrap();
    let (new, old) = (dir.path().join("new"), dir.path().join("old"));
    fs::write(&old, "contents").unwrap();
    let modes = [OFF, DIGESTS, DATA_CHECK];
    let mut cases: Vec<Vec<&str>> = Vec::new();
    for first in modes {
        for second in modes {
            cases.push(vec![OPT_IN, first, second]);
            cases.push(vec![OPT_IN, first, "--journal", "512", second]);
        }
        // Without the opt-in, before it, and with an option of the other formats.
        cases.push(vec![first]);
        cases.push(vec![first, OPT_IN]);
        cases.push(vec![OPT_IN, first, "--paged"]);
        cases.push(vec!["--paged", OPT_IN, first]);
        cases.push(vec![OPT_IN, first, OPT_IN]);
    }
    cases.push(vec![OPT_IN, OFF, DIGESTS, DATA_CHECK]);
    cases.push(vec![OPT_IN, "--integrity"]);
    for helper in [false, true] {
        for options in &cases {
            for path in [&new, &old] {
                let out = run(helper, path, options);
                let code = if helper { 1 } else { 64 };
                assert_eq!(out.status.code(), Some(code), "{options:?} {out:?}");
                let said = String::from_utf8(out.stderr).unwrap();
                assert!(said.contains("BLOCKS"), "{options:?} {said}");
                assert!(out.stdout.is_empty());
                assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
                assert_eq!(fs::read(&old).unwrap(), b"contents");
            }
        }
    }
    println!("REFUSED,option lists={}", cases.len());
}

#[test]
fn the_help_names_the_modes() {
    let topics: [(&str, &[&str]); 2] = [
        (cli::PRIMARY, &["format", "--help"]),
        (helpers::MKFS, &["--help"]),
    ];
    for (program, args) in topics {
        let out = Command::new(program).args(args).output().unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        for flag in [OPT_IN, OFF, DIGESTS, DATA_CHECK] {
            assert!(text.contains(flag), "{program}: {flag}");
        }
        assert!(text.contains("without file digests"), "{text}");
    }
}
