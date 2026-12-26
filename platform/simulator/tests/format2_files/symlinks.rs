// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! New symlinks: both forms, their limits, costs and refusals. The crash cases are
//! in `format2_crash/matrix.rs` and the damaged ones in `format2_fsck/cases.rs`.

use crate::{
    bench::{
        Bench, DATA_CHECK, MODES, Mode, PLAIN, Tools, id, link_in, name_in, started, step,
        survives, with,
    },
    desk::Sheets,
    model::{BLOCK, FileOp},
    rig::{Heap, poke, store},
    world::{Op, State},
};
use astrafs_core::format2::{
    Context,
    alloc::{Plan, PlanError},
    journal::storage::Resource,
    names::{BadName, BadTarget, NameError},
    query::{FileError, OpenFile},
    symlink::{INLINE_TARGET, read_link},
    view::View,
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

type Failed = FileError<SimError>;
type B<'b, 'w, 'a, 'l> = Bench<'b, 'w, 'a, 'l, Simulator>;

fn target(length: usize) -> Vec<u8> {
    (0..length).map(|i| b'a' + (i % 25) as u8).collect()
}

/// What `readlink` returns, with room for `most` bytes.
fn read(b: &mut B<'_, '_, '_, '_>, number: u64, most: usize) -> Result<Vec<u8>, Failed> {
    let mut out = vec![0xee; most];
    b.look(|files, _| {
        let mut view = View::new(&mut *files.device, files.writer);
        let file = OpenFile::new(id(number));
        let work = files.work.names();
        let length = read_link(&mut view, Some(&*files.data), &file, &mut out, work)?;
        assert!(out[length.min(most)..].iter().all(|b| *b == 0xee));
        out.truncate(length);
        Ok(out)
    })
}

fn make(b: &mut B<'_, '_, '_, '_>, name: &str, target: &[u8]) -> Result<u64, Failed> {
    b.plan(|files, plan, _| Ok(link_in(files, plan, 1, name.as_bytes(), target, 5)?))
}

/// Both ends of both forms, in each mode, with the exact blocks and images.
#[test]
fn both_forms() {
    assert_eq!(INLINE_TARGET, 112);
    for mode in MODES {
        for length in [1, 111, 112, 113, 4_094, 4_095] {
            let (image, ctx) = started(300, mode, 1);
            let text = target(length);
            let long = usize::from(length > 112);
            let (state, image) = with(&image, &ctx, mode, |b| {
                b.w.checkpoint();
                let old = b.w.state();
                let from = b.w.device.trace().len();
                assert_eq!(make(b, "link", &text), Ok(3));
                let trace = &b.w.device.trace()[from..];
                let count = |f: fn(&Operation) -> bool| trace.iter().filter(|o| f(o)).count();
                let writes = count(|o| matches!(o, Operation::Write(_)));
                let flushes = count(|o| matches!(o, Operation::Flush));
                let one_flush = mode == DATA_CHECK;
                println!(
                    "SYMLINK,{mode:?},length={length},images={},writes={writes},flushes={flushes}",
                    b.last.images
                );
                // Anchor, inode leaf and directory leaf, and for a new block its
                // bitmap block.
                let images = 3 + long;
                assert_eq!((b.last.images, b.last.data), (images, long));
                assert_eq!(writes, 1 + images + long);
                assert_eq!(flushes, if long == 0 || one_flush { 1 } else { 2 });
                let state = b.w.state();
                let r = &state.inodes[&3];
                assert_eq!((r.size, r.blocks, r.links), (length as u64, long as u64, 1));
                assert_eq!(r.mode, 0o120_640);
                assert_eq!(state.used.len(), old.used.len() + long);
                if long == 1 {
                    let cell = &state.files[&3].cells[&0];
                    let bytes = cell.bytes.as_ref().unwrap();
                    assert_eq!(bytes[..length], text);
                    assert!(bytes[length..].iter().all(|b| *b == 0), "old bytes remain");
                } else {
                    assert_eq!(r.target, text);
                }
                assert_eq!(read(b, 3, 5_000), Ok(text.clone()));
                // A short buffer gets the start and the full length.
                let mut start = text.clone();
                start.truncate(10);
                let mut some = read(b, 3, 10).unwrap();
                some.truncate(10);
                assert_eq!(some, start);
                state
            });
            survives(&image, &ctx, &state);
        }
    }
}

/// The targets that cannot be stored, and the names. Nothing has changed then.
#[test]
fn bad_targets_and_names() {
    let (image, ctx) = started(300, PLAIN, 1);
    with(&image, &ctx, PLAIN, |b| {
        let before = b.w.state();
        let mut nul = target(200);
        for (text, why) in [
            (Vec::new(), BadTarget::Empty),
            (target(4_096), BadTarget::TooLong),
            (vec![b'x'; 70_000], BadTarget::TooLong),
            (vec![0], BadTarget::Nul),
            (
                {
                    nul[199] = 0;
                    nul
                },
                BadTarget::Nul,
            ),
        ] {
            assert_eq!(make(b, "l", &text), Err(NameError::Target(why).into()));
        }
        for text in [target(5), target(500)] {
            assert_eq!(make(b, "file0", &text), Err(NameError::Exists.into()));
            let bad = NameError::Name(BadName::Dot);
            assert_eq!(make(b, ".", &text), Err(bad.into()));
            let not = b.plan(|files, plan, _| Ok(link_in(files, plan, 2, b"l", &text, 5)?));
            assert_eq!(not, Err(NameError::NotDirectory.into()));
            let gone = b.plan(|files, plan, _| Ok(link_in(files, plan, 9, b"l", &text, 5)?));
            assert_eq!(gone, Err(NameError::NotFound.into()));
        }
        assert!(b.w.state() == before);
        assert_eq!(read(b, 2, 100), Err(FileError::NotRegular));
        assert_eq!(read(b, 9, 100), Err(NameError::NotFound.into()));
    });
}

/// `text` is refused in a plan that has done other work before. That work commits,
/// and nothing of the symlink does.
fn refused(b: &mut B<'_, '_, '_, '_>, text: &[u8]) -> Failed {
    let mut seen = None;
    b.plan(|files, plan, _| {
        link_in(files, plan, 1, b"first", &target(300), 5)?;
        let (images, blocks) = (plan.images(), files.data.len());
        seen = Some(link_in(files, plan, 1, b"second", text, 5).unwrap_err());
        assert_eq!((plan.images(), files.data.len()), (images, blocks));
        Ok(())
    })
    .unwrap();
    let state = b.w.state();
    let names: Vec<_> = state.names[&1].values().map(|e| e.name.clone()).collect();
    assert!(names.contains(&b"first".to_vec()) && !names.contains(&b"second".to_vec()));
    assert_eq!(read(b, 3, 400), Ok(target(300)));
    seen.unwrap().into()
}

fn resource(error: Failed) -> Resource {
    match error {
        FileError::Inode(NameError::Plan(PlanError::Resource(r))) => r.resource,
        other => panic!("{other:?}"),
    }
}

/// Each bounded table of the caller, one too short.
#[test]
fn short_tables() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        let after = |text: &[u8], change: &dyn Fn(&mut B<'_, '_, '_, '_>)| {
            with(&image, &ctx, mode, |b| {
                change(b);
                let error = refused(b, text);
                b.w.sheets = Sheets::new(250, 128);
                b.table = vec![(0, 0); 512];
                b.heap.cap = None;
                assert_eq!(make(b, "second", text), Ok(4));
                assert_eq!(read(b, 4, 5_000), Ok(text.to_vec()));
                error
            })
            .0
        };
        let long = target(301);
        let error = after(&long, &|b| b.table.truncate(1));
        assert_eq!(resource(error), Resource::Pages);
        let error = after(&long, &|b| b.heap.cap = Some(1));
        assert_eq!(resource(error), Resource::Pages);
        // The first symlink takes 5 images. The next one asks for 56 more.
        let error = after(&long, &|b| b.w.sheets.homes.truncate(58));
        println!("SYMLINK IMAGES,{mode:?},{error:?}");
        // A short target needs no place in the data.
        with(&image, &ctx, mode, |b| {
            b.table.truncate(1);
            b.plan(|files, plan, _| {
                link_in(files, plan, 1, b"first", &target(300), 5)?;
                Ok(link_in(files, plan, 1, b"second", &target(9), 5)?)
            })
            .unwrap();
        });
    }
}

/// One plan has at most 256 data blocks with data checks. Files and symlinks share
/// that.
#[test]
fn data_check_limit() {
    let (image, ctx) = started(600, DATA_CHECK, 1);
    with(&image, &ctx, DATA_CHECK, |b| {
        let mut run = |blocks: usize| {
            b.plan(|files, plan, _| {
                let mut file = OpenFile::new(id(2));
                let write = FileOp::Write(0, vec![7; blocks * 4096]);
                assert_eq!(
                    step(files, plan, &mut file, &write, 5)?,
                    blocks as u64 * BLOCK
                );
                Ok(link_in(files, plan, 1, b"l", &target(1_000), 5)?)
            })
        };
        assert_eq!(resource(run(256).unwrap_err()), Resource::Pages);
        assert_eq!(run(255), Ok(3));
    });
}

/// Several in one plan with a rename over one of them and an abort in between.
#[test]
fn several_in_one_plan() {
    for mode in MODES {
        let (image, ctx) = started(300, mode, 1);
        let (state, image) = with(&image, &ctx, mode, |b| {
            let before = b.w.state();
            let result: Result<(), Failed> = b.plan(|files, plan, _| {
                link_in(files, plan, 1, b"gone", &target(900), 5)?;
                Err(FileError::NotRegular)
            });
            assert_eq!(result, Err(FileError::NotRegular));
            assert!(b.w.state() == before);
            let made = b.plan(|files, plan, _| {
                let mut made = Vec::new();
                for (i, length) in [900, 8, 901, 112, 113].into_iter().enumerate() {
                    let name = format!("l{i}");
                    made.push(link_in(
                        files,
                        plan,
                        1,
                        name.as_bytes(),
                        &target(length),
                        5,
                    )?);
                }
                // Its own block is staged, so this frees one that nobody saw.
                name_in(
                    files,
                    plan,
                    &Op::Rename(1, b"l1".into(), 1, b"l0".into(), true),
                    5,
                )?;
                Ok(made)
            });
            assert_eq!(made, Ok(vec![3, 4, 5, 6, 7]));
            assert_eq!(read(b, 4, 200), Ok(target(8)));
            assert_eq!(read(b, 5, 2_000), Ok(target(901)));
            assert_eq!(read(b, 7, 200), Ok(target(113)));
            b.w.state()
        });
        survives(&image, &ctx, &state);
    }
}

/// A group fills up. The last symlinks are refused as a whole, and removals make
/// room again.
#[test]
fn a_full_group() {
    for mode in MODES {
        let (image, ctx) = started(90, mode, 1);
        with(&image, &ctx, mode, |b| {
            let mut made = 0;
            let error = loop {
                let before = b.w.state();
                match make(b, &format!("l{made}"), &target(2_000)) {
                    Ok(_) => made += 1,
                    Err(error) => {
                        assert!(b.w.state() == before);
                        break error;
                    }
                }
            };
            let full = |e| {
                matches!(
                    e,
                    FileError::Inode(NameError::Plan(PlanError::NoSpace { .. }))
                )
            };
            assert!(full(error), "{error:?}");
            assert!(made > 20, "{made}");
            for i in 0..made {
                let gone = Op::Rename(1, format!("l{i}").into(), 1, b"l0".into(), true);
                b.plan(|files, plan, _| Ok(name_in(files, plan, &gone, 6)?))
                    .unwrap();
            }
            // They wait as orphans, and their blocks are still in use.
            let state = b.w.state();
            assert_eq!(state.orphans.len(), made - 1);
        });
    }
}

/// A read that fails anywhere. Before the first change the plan is as before and goes
/// on. After it the plan is of no use, and the group has not changed.
#[test]
fn a_failed_read_at_every_step() {
    let link = |files: &mut Tools<'_, '_, '_, '_, Simulator>, plan: &mut Plan<'_, Heap>| {
        link_in(files, plan, 1, b"l", &target(700), 5)
    };
    for mode in [PLAIN, DATA_CHECK] {
        let (image, ctx) = started(300, mode, 20);
        let (mut goes_on, mut spoiled) = (0, 0);
        for at in 0.. {
            let (failed, _) = with(&image, &ctx, mode, |b| {
                let before = b.w.state();
                let mut failed = false;
                let result = b.plan(|files, plan, _| {
                    let next = files.device.trace().len() + at;
                    let fault = Fault::Io(Edge::Before);
                    files.device.inject_at(next, fault).unwrap();
                    let first = link(files, plan);
                    failed = first.is_err();
                    if failed && plan.images() == 0 {
                        assert_eq!(files.data.len(), 0);
                        goes_on += 1;
                        link(files, plan)?;
                    } else if failed {
                        spoiled += 1;
                        assert_eq!(link(files, plan), Err(PlanError::Unfinished.into()));
                        return Err(first.unwrap_err().into());
                    }
                    Ok(())
                });
                if !failed {
                    // Behind the last read the fault hits the commit.
                    return false;
                }
                if result.is_err() {
                    assert!(b.w.state() == before);
                    assert_eq!(make(b, "l", &target(700)), Ok(22));
                }
                assert_eq!(read(b, 22, 700), Ok(target(700)));
                failed
            });
            if !failed {
                break;
            }
        }
        assert!(goes_on > 3 && spoiled > 0, "{goes_on}, {spoiled}");
    }
}

fn with_link(mode: Mode) -> (Image, Context, State) {
    let (image, ctx) = started(300, mode, 1);
    let (state, image) = with(&image, &ctx, mode, |b| {
        make(b, "l", &target(700)).unwrap();
        b.w.checkpoint();
        b.w.state()
    });
    (image, ctx, state)
}

/// Digests find a changed target. Without them its bytes come back as they are.
#[test]
fn a_damaged_target() {
    for mode in MODES {
        let (image, ctx, state) = with_link(mode);
        let block = state.files[&3].cells[&0].physical;
        let image = poke(&image, block, |b| b[3_000] ^= 1);
        with(&image, &ctx, mode, |b| {
            let got = read(b, 3, 700);
            if mode == PLAIN {
                assert_eq!(got, Ok(target(700)));
            } else {
                assert!(matches!(got, Err(FileError::Damaged { .. })), "{got:?}");
            }
        });
        // A block of zeros from a device that lost the write.
        let image = store(&image, &[(block, [0; 4096])]);
        with(&image, &ctx, mode, |b| {
            assert_eq!(read(b, 3, 700).is_ok(), mode == PLAIN);
        });
    }
}
