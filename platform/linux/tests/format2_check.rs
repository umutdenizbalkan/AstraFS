// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The two check commands and the summary repair on format 2 image files: the golden
//! images with their stored reports, and each damaged variant with its findings and
//! exit codes. The images and the damage come from the simulator tests.
//!
//! `ASTRAFS_GOLDEN_WRITE=1` writes the reports.

#[allow(dead_code)]
#[path = "../../simulator/tests/format2_fsck/cases.rs"]
mod cases;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2_fsck/pack.rs"]
mod pack;
#[allow(dead_code)]
#[path = "../../simulator/tests/format2/rig.rs"]
mod rig;

use astrafs_core::{
    ReadBlocks,
    format2::{
        Context,
        fsck::Status,
        header::{Features, VolumeHeader},
        journal::tail::Tail,
        mkfs::Integrity,
    },
};
use astrafs_simulator::{Image, Simulator};
use cases::{Edit, cases, folder, golden, image_of};
use rig::{peek, poke};
use std::{
    fs,
    os::unix::fs::FileExt,
    path::Path,
    process::{Command, Output},
};
use tempfile::tempdir;

const ASTRAFS: &str = env!("CARGO_BIN_EXE_astrafs");
const FSCK: &str = env!("CARGO_BIN_EXE_astrafs-fsck");

fn run(program: &str, args: &[&str], path: &Path, options: &[&str]) -> (i32, String, String) {
    let mut command = Command::new(program);
    let Output {
        status,
        stdout,
        stderr,
    } = command.args(args).arg(path).args(options).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (status.code().unwrap(), text(stdout), text(stderr))
}

fn astrafs(path: &Path, command: &str, options: &[&str]) -> (i32, String, String) {
    run(ASTRAFS, &[command], path, options)
}

fn bytes(image: &Image) -> Vec<u8> {
    let blocks = Simulator::reopen(image.clone()).capacity().unwrap();
    (0..blocks).flat_map(|b| peek(image, b)).collect()
}

/// The word of a status, the exit code of `astrafs check` and that of `fsck.astrafs`.
fn exit(status: Status) -> (&'static str, i32, i32) {
    match status {
        Status::Clean => ("clean", 0, 0),
        Status::Degraded => ("degraded", 1, 4),
        Status::ReplayRequired => ("replay_required", 2, 4),
        Status::ReplayRequiredDegraded => ("replay_required_degraded", 3, 4),
        Status::Unsupported => ("unsupported", 8, 8),
        Status::Corrupt => ("corrupt", 4, 4),
        Status::ResourceLimit => ("resource_limit", 16, 8),
    }
}

#[test]
fn golden_reports() {
    let dir = tempdir().unwrap();
    let mut names: Vec<_> = fs::read_dir(folder())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "gold"))
        .map(|p| p.file_stem().unwrap().to_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(names.len(), 11);
    for name in names {
        let image = golden(&name);
        let sum = fs::read_to_string(folder().join(format!("{name}.sha256"))).unwrap();
        assert_eq!(sum.trim(), pack::sha256(&image));
        let path = dir.path().join(&name);
        fs::write(&path, &image).unwrap();

        let (code, out, err) = astrafs(&path, "check", &["--data"]);
        let stored = folder().join(format!("{name}.txt"));
        if std::env::var_os("ASTRAFS_GOLDEN_WRITE").is_some() {
            fs::write(&stored, &out).unwrap();
        }
        assert_eq!(out, fs::read_to_string(&stored).unwrap(), "{name}");
        assert_eq!(err, "");
        let replay = name.starts_with("pending") || name == "groups";
        let (word, native, linux) = match replay {
            true => exit(Status::ReplayRequired),
            false => exit(Status::Clean),
        };
        assert_eq!(code, native, "{name}");
        assert!(out.starts_with(&format!("status={word} format=2\n")));
        let (code, out, _) = run(FSCK, &["-n"], &path, &[]);
        assert_eq!(code, linux, "{name}");
        assert!(out.starts_with(&format!("status={word} format=2\n")));
        assert!(fs::read(&path).unwrap() == image, "{name} was written");
    }
}

/// The value of `key=` in a line of a report.
fn value<'l>(line: &'l str, key: &str) -> Option<&'l str> {
    line.split(' ')
        .find_map(|word| word.strip_prefix(key)?.strip_prefix('='))
}

#[test]
fn each_rule_has_its_line_and_exit_code() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    for case in cases() {
        let mut edit = Edit::new(case.base);
        let want = (case.edit)(&mut edit);
        let image = bytes(&edit.image);
        fs::write(&path, &image).unwrap();
        let options: &[&str] = if case.data { &["--data"] } else { &[] };
        let (code, out, _) = astrafs(&path, "check", options);
        let (word, native, linux) = exit(case.status);
        assert_eq!(code, native, "{}: {out}", case.name);
        assert!(
            out.starts_with(&format!("status={word} format=2\n")),
            "{}",
            case.name
        );
        let lines: Vec<_> = out
            .lines()
            .filter(|l| l.starts_with("finding=") && value(l, "finding") != Some("free_count"))
            .collect();
        assert_eq!(lines.len(), want.len(), "{}: {out}", case.name);
        for (line, want) in lines.iter().zip(&want) {
            let number = |n: Option<u64>| n.map(|n| n.to_string());
            assert_eq!(value(line, "finding"), Some(want.code.name()));
            assert_eq!(value(line, "block"), number(want.block).as_deref());
            assert_eq!(value(line, "inode"), number(want.inode).as_deref());
        }
        // The helper has no option for file data.
        if !case.data {
            let (code, helper, _) = run(FSCK, &["-n"], &path, &[]);
            assert_eq!(code, linux, "{}", case.name);
            assert_eq!(helper, out, "{}", case.name);
        }
        assert!(
            fs::read(&path).unwrap() == image,
            "{} was written",
            case.name
        );
    }
}

/// What the scan of the journal finds is not what `--data` finds, and the line `data=` is
/// only about the latter.
#[test]
fn journal_damage_is_not_a_scrub() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    // The third of four pending transactions writes this block, and it stays mapped.
    let damaged = |base, cut: bool| {
        let mut edit = Edit::new(base);
        let g = edit.ctx.group;
        let is = |n: &u64| peek(&edit.image, *n).starts_with(b"AstraFS golden block 100\n");
        let block = (g.data_start()..g.end()).find(is).unwrap();
        edit.image = poke(&edit.image, block, |b| b[0] ^= 1);
        if cut {
            let newest = *edit.live().last().unwrap();
            edit.image = poke(&edit.image, newest, |b| b.fill(0));
        }
        fs::write(&path, bytes(&edit.image)).unwrap();
        block
    };
    let ask = |options: &[&str], status: Status, wanted: [&str; 2], data: &str| {
        let (code, out, err) = astrafs(&path, "check", options);
        let (word, native, _) = exit(status);
        assert_eq!((code, &*err), (native, ""), "{out}");
        assert!(out.starts_with(&format!("status={word} format=2\n")));
        let line = out.lines().find(|l| l.starts_with("data=")).unwrap();
        assert_eq!(line, data);
        let found: Vec<_> = out
            .lines()
            .filter(|l| l.starts_with("finding=") && value(l, "finding") != Some("free_count"))
            .collect();
        let wanted: Vec<_> = wanted.into_iter().filter(|w| !w.is_empty()).collect();
        assert_eq!(found.len(), wanted.len(), "{out}");
        for (line, start) in found.iter().zip(&wanted) {
            assert!(line.starts_with(start), "{line} {start}");
        }
    };
    let quiet = "data=not_requested written_blocks=18 compared_blocks=0 mismatched_blocks=0";
    let whole = "data=compared written_blocks=18 compared_blocks=18 mismatched_blocks=";

    let block = damaged("pending-data-check", false);
    let journal = format!("finding=journal_data group=1 block={block} inode=5 logical=3");
    let digest = format!("finding=digest group=1 block={block} inode=5 logical=3 cause=");
    ask(&[], Status::Corrupt, [&journal, ""], quiet);
    let one = format!("{whole}1");
    ask(&["--data"], Status::Corrupt, [&journal, &digest], &one);

    // Without the fourth it is the newest, and recovery would discard it.
    damaged("pending-data-check", true);
    let replay = Status::ReplayRequired;
    ask(
        &[],
        replay,
        ["", ""],
        "data=not_requested written_blocks=17 compared_blocks=0 mismatched_blocks=0",
    );
    ask(
        &["--data"],
        replay,
        ["", ""],
        "data=compared written_blocks=17 compared_blocks=17 mismatched_blocks=0",
    );

    // Two flushes: nobody looks before the scrub does.
    damaged("pending-digests", false);
    ask(&[], replay, ["", ""], quiet);
    ask(&["--data"], Status::Corrupt, [&digest, ""], &one);

    // No digest, no answer.
    damaged("pending-plain", false);
    ask(&[], replay, ["", ""], quiet);
    let none = "data=unverifiable written_blocks=18 compared_blocks=0 mismatched_blocks=0";
    ask(&["--data"], replay, ["", ""], none);
}

/// The real commands with a refused allocation. The image is sparse and claims 4 TiB,
/// so the table of owners needs 128 MiB, and the process may take half of that. Only
/// what the check reads before is written. A broken rule still gives `corrupt`.
#[test]
fn refused_memory() {
    let config = rig::config(1 << 30, 1, 512, Integrity::Off);
    let header = VolumeHeader {
        blocks: config.blocks,
        volume_id: config.volume_id,
        generation: 1,
        features: Features::default(),
        groups: config.groups,
        journal: config.journal,
        hash_key: config.hash_key,
        label: config.label,
    };
    let mut copies = [[0; 4096]; 2];
    let [first, second] = &mut copies;
    let decoded = header.encode(0, first).unwrap();
    header.encode(1, second).unwrap();
    let ctx = Context::new(&decoded, 1).unwrap();
    let dir = tempdir().unwrap();
    for (epoch, word, native, linux) in [(0, "resource_limit", 16, 8), (u64::MAX, "corrupt", 4, 4)]
    {
        let tail = Tail {
            k: 1,
            c: 1,
            next: ctx.group.ring_start(),
            chain: 0,
            flags: 0,
            epoch,
            floor: 0,
        };
        let mut block = [0; 4096];
        tail.encode(&ctx, &mut block).unwrap();
        let path = dir.path().join(word);
        let file = fs::File::create(&path).unwrap();
        file.set_len(config.blocks * 4096).unwrap();
        let blocks = (0..).zip(copies).chain(rig::both(&ctx, tail.slot(), block));
        for (at, block) in blocks {
            file.write_all_at(&block, at * 4096).unwrap();
        }
        drop(file);
        for (program, args, code) in [(ASTRAFS, &["check"][..], native), (FSCK, &["-n"], linux)] {
            let limited = ["-c", r#"ulimit -v 65536 && exec "$0" "$@""#, program];
            let args = [&limited[..], args].concat();
            let (exit, out, err) = run("sh", &args, &path, &[]);
            assert_eq!(exit, code, "{out}{err}");
            assert!(
                out.starts_with(&format!("status={word} format=2\n")),
                "{out}"
            );
            assert_eq!(out.contains("finding=counters"), word == "corrupt", "{out}");
            assert!(out.contains("memory=Owned { needed: "), "{out}");
            assert!(
                out.contains("finding=unchecked group=1 part=Group"),
                "{out}"
            );
        }
    }
}

/// Images that give no volume.
#[test]
fn headers_that_do_not_open() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let good = image_of(&golden("fresh"));
    let both = |change: fn(&mut astrafs_core::Block)| {
        let image = poke(&good, 0, change);
        bytes(&poke(&image, 1, change))
    };
    let table: [(Vec<u8>, i32, &str); 4] = [
        // Both copies damaged, and the version still says 2.
        (both(|b| b[300] ^= 1), 4, "status=corrupt format=2 header="),
        (
            both(|b| {
                b[64] |= 2;
                rig::reseal(b);
            }),
            8,
            "status=unsupported format=2 header=",
        ),
        (
            both(|b| {
                b[84] = 1;
                rig::reseal(b);
            }),
            4,
            "status=corrupt format=2 header=",
        ),
        // The file is shorter than the volume.
        (
            bytes(&good)[..600 * 4096].to_vec(),
            4,
            "status=corrupt format=2 geometry=",
        ),
    ];
    for (image, expected, text) in table {
        fs::write(&path, &image).unwrap();
        let (code, out, err) = astrafs(&path, "check", &[]);
        assert_eq!((code, out.as_str()), (expected, ""), "{err}");
        assert!(err.starts_with(text), "{err}");
        let (code, _, helper) = run(FSCK, &["-n"], &path, &[]);
        assert_eq!(code, if expected == 8 { 8 } else { 4 });
        assert_eq!(helper, err);
        assert!(fs::read(&path).unwrap() == image);
    }
}

#[test]
fn data_is_for_format_2() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy");
    astrafs_linux::format(&path, 96, [3; 16]).unwrap();
    let (code, out, _) = astrafs(&path, "check", &[]);
    assert_eq!(code, 0);
    assert!(out.starts_with("status=clean") && !out.contains("format=2"));
    let (code, out, err) = astrafs(&path, "check", &["--data"]);
    assert_eq!((code, out.as_str()), (64, ""));
    assert!(err.contains("format 2"));
    let (code, _, err) = astrafs(&path, "repair", &["--summaries"]);
    assert_eq!(
        (code, err.as_str()),
        (4, "status=refused reason=NotFormat2\n")
    );
    assert_eq!(astrafs(&path, "check", &["--data", "--data"]).0, 64);
    assert_eq!(astrafs(&path, "check", &["--deep"]).0, 64);
}

#[test]
fn summaries_preview_then_apply() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let mut edit = Edit::new("filled-plain");
    let home = edit.ctx.group.summary_start();
    let good = peek(&edit.image, home);
    edit.image = poke(&edit.image, home, |b| b[64] ^= 1);
    let bad = bytes(&edit.image);
    fs::write(&path, &bad).unwrap();
    assert_eq!(astrafs(&path, "check", &[]).0, 1);

    let (code, out, _) = astrafs(&path, "repair", &["--summaries"]);
    let line = |status, mode| {
        format!(
            "status={status} mode={mode} action=summaries format=2 blocks=1\n\
             summary={home} group=1\n"
        )
    };
    assert_eq!((code, out), (0, line("planned", "preview")));
    assert!(fs::read(&path).unwrap() == bad);

    let (code, out, _) = astrafs(&path, "repair", &["--summaries", "--apply"]);
    assert_eq!((code, out), (0, line("applied", "apply")));
    let mut end = fs::read(&path).unwrap();
    let at = home as usize * 4096;
    assert!(end[at + 64..at + 4092] == good[64..4092]);
    end[at..at + 4096].copy_from_slice(&bad[at..at + 4096]);
    assert!(end == bad, "another block changed");
    assert_eq!(astrafs(&path, "check", &[]).0, 0);
    for options in [&["--summaries"][..], &["--summaries", "--apply"]] {
        let (code, out, _) = astrafs(&path, "repair", options);
        assert_eq!(code, 0);
        assert!(out.starts_with("status=unchanged"), "{out}");
    }
}

#[test]
fn summaries_refuse_other_damage() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    let damaged = |base: &str, other: Option<u64>| {
        let edit = Edit::new(base);
        let home = edit.ctx.group.summary_start();
        let image = poke(&edit.image, home, |b| b[64] ^= 1);
        bytes(&match other {
            Some(block) => poke(&image, block, |b| b[70] ^= 1),
            None => image,
        })
    };
    let table = [
        (damaged("pending-plain", None), "Replay"),
        (damaged("filled-plain", Some(2)), "Finding(Anchor)"),
        (damaged("filled-plain", Some(1)), "Finding(HeaderCopy)"),
    ];
    for (image, reason) in table {
        fs::write(&path, &image).unwrap();
        for options in [&["--summaries"][..], &["--summaries", "--apply"]] {
            let (code, out, err) = astrafs(&path, "repair", options);
            assert_eq!((code, out.as_str()), (4, ""));
            assert_eq!(err, format!("status=refused reason={reason}\n"));
            assert!(fs::read(&path).unwrap() == image);
        }
    }
    // The actions of the legacy format do not touch a format 2 image.
    let image = golden("filled-plain");
    fs::write(&path, &image).unwrap();
    for action in ["--header", "--replay", "--catalog"] {
        let (code, ..) = astrafs(&path, "repair", &[action, "--apply"]);
        assert_ne!(code, 0, "{action}");
        assert!(fs::read(&path).unwrap() == image);
    }
    assert_eq!(astrafs(&path, "repair", &["--summaries", "--data"]).0, 64);
    assert_eq!(astrafs(&path, "repair", &["--apply", "--summaries"]).0, 64);
}
