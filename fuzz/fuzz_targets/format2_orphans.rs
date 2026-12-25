// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Lives of files: names, uses, contents, truncates of more than one transaction,
//! reclamation, dropped plans, checkpoints and restarts.
//!
//! On a sound group the input chooses the steps. Plain lists of names and uses and the
//! block model of the simulator tests know what each step may change, and an
//! independent reader checks the group. On a group with changed blocks, resealed or
//! not, every call ends within its bounds and a refused one writes nothing.

#![no_main]
#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/bench.rs"]
mod bench;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/desk.rs"]
mod desk;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/fixture.rs"]
mod fixture;
#[allow(dead_code, unused_imports)]
#[path = "../../platform/simulator/tests/format2_files/generated.rs"]
mod generated;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/graft.rs"]
mod graft;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_trees/grove.rs"]
mod grove;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_orphans/lab.rs"]
mod lab;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_files/model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_orphans/random.rs"]
mod random;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2_names/world.rs"]
mod world;

use astrafs_core::format2::{Context, inode::record_crc, reclaim::Reclaimed};
use astrafs_properties::format2::Fields;
use astrafs_simulator::{Image, Operation};
use bench::{MODES, Mode};
use lab::{fragmented, lab, unlink};
use libfuzzer_sys::fuzz_target;
use model::{BLOCK, FileOp};
use rig::{peek, reseal, store};
use std::sync::OnceLock;
use world::Op;

struct Seed {
    mode: Mode,
    image: Image,
    ctx: Context,
    /// Metadata blocks in use, for damage.
    live: Vec<u64>,
}

/// Groups with a truncate that goes on, files without names and one with a name.
fn seeds() -> &'static [Seed] {
    static SEEDS: OnceLock<Vec<Seed>> = OnceLock::new();
    SEEDS.get_or_init(|| {
        MODES
            .map(|mode| {
                let (image, ctx) = fragmented(mode, 11, 8);
                let (used, image) = lab(&image, &ctx, mode, |l| {
                    l.b.learn(2);
                    l.open(2);
                    for i in 0..4 {
                        let name = format!("n{i}");
                        let number = l.make(&name);
                        l.open(number);
                        l.run(number, &FileOp::Write(0, vec![i; 9_000]));
                        if i > 0 {
                            l.name(&unlink(&name)).unwrap();
                        }
                    }
                    l.b.w.sheets = desk::Sheets::new(250, 20);
                    assert_eq!(l.chunk(2, &FileOp::Truncate(9 * BLOCK)), Ok(1));
                    l.b.w.checkpoint();
                    l.state().used
                });
                let named = |b: &u64| peek(&image, *b).starts_with(b"AFS2");
                let g = ctx.group;
                let mut live: Vec<_> = used.into_iter().filter(named).collect();
                live.extend([g.start(), g.summary_start(), g.bitmap_start()]);
                Seed {
                    mode,
                    image,
                    ctx,
                    live,
                }
            })
            .into()
    })
}

fn damaged(seed: &Seed, fields: &mut Fields<'_>) {
    let mut blocks = Vec::new();
    for _ in 0..1 + fields.u8() % 3 {
        let home = seed.live[usize::from(fields.u8()) % seed.live.len()];
        let mut page = peek(&seed.image, home);
        for _ in 0..1 + fields.u8() % 3 {
            match fields.u8() % 4 {
                0 => page[usize::from(fields.u8() % 64)] = fields.u8(),
                1 => {
                    let at = 64 + 4 * usize::from(fields.u8());
                    page[at..at + 8].copy_from_slice(&u64::from(fields.u8()).to_le_bytes());
                }
                2 => {
                    let at = 64 + 8 * usize::from(fields.u8() % 64);
                    page[at..at + 8].copy_from_slice(&fields.u64().to_le_bytes());
                }
                _ => page[usize::from(fields.u16()) % 4092] = fields.u8(),
            }
        }
        if page.starts_with(b"AFS2INOD") && page[36] == 0 {
            for record in page[64..64 + 15 * 256].as_chunks_mut::<256>().0 {
                if record.iter().any(|b| *b != 0) {
                    let crc = record_crc(record);
                    record[252..].copy_from_slice(&crc.to_le_bytes());
                }
            }
            if !fields.u8().is_multiple_of(8) {
                grove::seal(&mut page);
            }
        } else if !fields.u8().is_multiple_of(8) {
            reseal(&mut page);
        }
        blocks.push((home, page));
    }
    let image = store(&seed.image, &blocks);
    lab(&image, &seed.ctx, seed.mode, |l| {
        for number in [2, 3, 4] {
            let _ = l.try_open(number);
        }
        for _ in 0..8 {
            let from = l.b.w.device.trace().len();
            let result = match fields.u8() % 6 {
                0 => {
                    l.b.w
                        .run(&Op::Unlink(1, b"n0".to_vec()))
                        .map(|_| Reclaimed::Passed)
                        .map_err(|_| ())
                }
                1 => {
                    let number = 2 + u64::from(fields.u8() % 6);
                    let opens = &mut l.opens;
                    l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, number))
                        .map_err(|_| ())
                }
                2 if !l.handles.is_empty() => {
                    let number = *l.handles.keys().next().unwrap();
                    let size = u64::from(fields.u16()) * 99;
                    let (opens, handle) = (&mut l.opens, &l.handles[&number][0]);
                    l.b.plan(|files, plan, _| {
                        let file = opens.file(handle).unwrap();
                        bench::step(files, plan, file, &FileOp::Truncate(size), 5)
                    })
                    .map(|_| Reclaimed::Passed)
                    .map_err(|_| ())
                }
                _ => l.reclaim().map_err(|_| ()),
            };
            assert!(l.b.w.last.images <= 195);
            if result.is_err() {
                let writes = l.b.w.device.trace()[from..].iter();
                let mut writes = writes.filter(|o| matches!(o, Operation::Write(_)));
                assert!(writes.next().is_none(), "a refused call has written");
            }
            if result == Ok(Reclaimed::Idle) || l.b.w.writer.is_stopped() {
                break;
            }
        }
    });
}

fuzz_target!(|input: &[u8]| {
    let seeds = seeds();
    let mut fields = Fields::new(input);
    let mode = usize::from(fields.u8());
    let seed = &seeds[mode % seeds.len()];
    // The length changes often. A byte would keep the kind of an input, and lives
    // would crowd out the damaged groups.
    if input.len().is_multiple_of(4) {
        let blocks = [600, 300, 72][usize::from(fields.u8() % 3)];
        let mut pick = |n: u64| u64::from(fields.u16()) % n;
        // Long lives with several restarts are in the simulator tests.
        random::live(seed.mode, blocks, 1, 18, &mut pick);
    } else {
        damaged(seed, &mut fields);
    }
});
