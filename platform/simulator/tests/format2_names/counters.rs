// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Regressions of the second PR #48 review: an anchor that counts a file as a
//! directory, and an empty directory with a link too many.

use crate::{
    desk::Sheets,
    plant::{Plant, packed},
    refusals::b,
    review::{
        Edit, OwnEdit, check_stopped, check_usable, edit_anchor, edit_inode, field, planned,
        same_anchor, unrelated,
    },
    rig::mutations,
    world::{Done, ORDERS, Op, World, apply, fresh, name, on, recovered},
};
use astrafs_core::format2::{
    Context,
    alloc::{Need, PlanError},
    error::Field,
    names::{InodeId, NameError, lookup_name, read_directory},
    namespace::Namespace,
    view::ViewError,
};
use astrafs_simulator::{Edge, Fault, Operation, SimError, Simulator};

/// Name, inode, `d_type`.
type Named = (&'static str, u64, u8);

/// Eight directories and four files. `/a/b/c` holds the empty directory `d`
/// and the file `f`. `/l` holds only the file `f` and `/m` only the empty
/// directory `n`. `/x` and `/y` are files.
fn mixed(ctx: &Context) -> Plant {
    let mut plant = Plant::new(ctx, 0);
    let dirs = [(2, 1), (3, 2), (4, 3), (5, 4), (9, 1), (11, 1), (12, 11)];
    for (number, parent) in dirs {
        plant.add_dir(number, parent);
    }
    for number in [6, 7, 8, 10] {
        plant.add_file(number);
    }
    let names: [(u64, &[Named]); 6] = [
        (
            1,
            &[
                ("a", 2, 4),
                ("x", 7, 8),
                ("y", 8, 8),
                ("l", 9, 4),
                ("m", 11, 4),
            ],
        ),
        (2, &[("b", 3, 4)]),
        (3, &[("c", 4, 4)]),
        (4, &[("d", 5, 4), ("f", 6, 8)]),
        (9, &[("f", 10, 8)]),
        (11, &[("n", 12, 4)]),
    ];
    for (dir, entries) in names {
        let mut lines: Vec<_> = entries
            .iter()
            .map(|(n, inode, kind)| (plant.key(n.as_bytes(), 0), *inode, *kind, b(n)))
            .collect();
        lines.sort_unstable();
        let plot = packed(lines.len(), lines.len());
        plant.dirs.insert(dir, (lines, plot));
    }
    plant.inode_plot = packed(12, 15);
    plant.next_inode = 13;
    plant.count_links();
    plant
}

/// The root directory and one empty file.
fn single(ctx: &Context) -> Plant {
    let mut plant = Plant::new(ctx, 1);
    let line = (plant.key(b"x", 0), 2, 8, b("x"));
    plant.dirs.insert(1, (vec![line], packed(1, 1)));
    plant.count_links();
    plant
}

fn mv(from: u64, old: &str, to: u64, new: &str) -> Op {
    Op::Rename(from, b(old), to, b(new), true)
}

fn links(number: u64, count: u32) -> OwnEdit {
    Box::new(move |ns, plan| {
        edit_inode(ns, plan, number, |r| {
            r[20..24].copy_from_slice(&count.to_le_bytes());
        });
    })
}

/// When an operation meets the damage.
#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    /// Before its first change, so the plan can go on without it.
    First,
    /// When the directory is empty. The plan can only be dropped.
    Emptied,
}

struct Case {
    what: &'static str,
    plant: fn(&Context) -> Plant,
    damage: OwnEdit,
    op: Op,
    wrong: Field,
    when: When,
}

/// F6: the anchor counts more directories than can be left.
fn anchors() -> Vec<Case> {
    let case = |what, plant, damage, op| Case {
        what,
        plant,
        damage,
        op,
        wrong: Field::Directories,
        when: When::First,
    };
    vec![
        case(
            "the only file is unlinked",
            single,
            Box::new(edit_anchor(|a| a.directories = 2)),
            Op::Unlink(1, b("x")),
        ),
        case(
            "one of four files is unlinked",
            mixed,
            Box::new(edit_anchor(|a| a.directories = 12)),
            Op::Unlink(4, b("f")),
        ),
        case(
            "a file replaces another",
            mixed,
            Box::new(edit_anchor(|a| a.directories = 12)),
            mv(1, "x", 1, "y"),
        ),
        case(
            "a file replaces one in another directory",
            mixed,
            Box::new(edit_anchor(|a| a.directories = 12)),
            mv(9, "f", 4, "f"),
        ),
    ]
}

/// F7: a directory gets empty with a link too many.
fn emptied() -> Vec<Case> {
    [
        (
            "the only subdirectory moves away",
            links(3, 4),
            mv(3, "c", 1, "c"),
        ),
        (
            "the last file is unlinked",
            links(9, 3),
            Op::Unlink(9, b("f")),
        ),
        ("the last file moves away", links(9, 3), mv(9, "f", 1, "f")),
        (
            "the last file replaces another",
            links(9, 3),
            mv(9, "f", 1, "x"),
        ),
        (
            "the last subdirectory is removed",
            links(11, 4),
            Op::Rmdir(11, b("n")),
        ),
        (
            "the last subdirectory replaces another",
            links(11, 4),
            mv(11, "n", 4, "d"),
        ),
    ]
    .into_iter()
    .map(|(what, damage, op)| Case {
        what,
        plant: mixed,
        damage,
        op,
        wrong: Field::LinkCount,
        when: When::Emptied,
    })
    .collect()
}

/// F7: a directory is empty with a link too many. The operations that already
/// refused before are left out: the removal of the directory.
fn empty() -> Vec<Case> {
    [
        ("a file is created in it", Op::Create(5, b("z"))),
        ("a directory is made in it", Op::Mkdir(5, b("z"))),
        ("a file is linked into it", Op::Link(7, 5, b("z"))),
        ("a file moves into it", mv(1, "x", 5, "z")),
        ("a directory moves into it", mv(1, "l", 5, "z")),
        ("it moves", mv(4, "d", 1, "z")),
        ("a name in it is unlinked", Op::Unlink(5, b("z"))),
    ]
    .into_iter()
    .map(|(what, op)| Case {
        what,
        plant: mixed,
        damage: links(5, 3),
        op,
        wrong: Field::LinkCount,
        when: When::First,
    })
    .collect()
}

fn all() -> Vec<Case> {
    let mut all = anchors();
    all.extend(emptied());
    all.extend(empty());
    all
}

/// Commit the damage alone. Its blocks stay in pins or go to their homes.
fn commit(w: &mut World<'_, '_, '_, Simulator>, damage: Edit<'_>, home: bool) {
    w.plan(|ns, plan| {
        let need = Need::images(2);
        ns.ledger.join(ns.device, ns.writer, plan, &need)?;
        damage(ns, plan);
        Ok(())
    })
    .unwrap();
    if home {
        w.checkpoint();
    }
}

/// The damage is committed. Whatever the caller has staged and wherever the
/// blocks are, the operation is refused without a write or a flush, and the
/// group stops.
fn stops(cases: &[Case]) {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let (mut count, mut most) = (0, 0);
    for case in cases {
        let image = (case.plant)(&ctx).image(&new);
        for home in [false, true] {
            // The one-file group has no second directory to edit.
            let edits = unrelated(&ctx);
            let fit = if (case.plant)(&ctx).inodes.len() == 2 {
                2
            } else {
                4
            };
            let edits = edits[..fit].iter().map(|(n, e)| (*n, Some(&**e)));
            for (beside, edit) in [("nothing", None)].into_iter().chain(edits) {
                let what = format!("{} beside {beside}, in homes: {home}", case.what);
                on(&image, &ctx, ORDERS[0], |w| {
                    commit(w, &*case.damage, home);
                    assert!(!w.writer.is_stopped());
                    let edits: Vec<Edit<'_>> = edit.into_iter().collect();
                    let from = w.device.trace().len();
                    let result = planned(w, &edits, std::slice::from_ref(&case.op)).remove(0);
                    let Err(error @ NameError::View(ViewError::Structure(_))) = result else {
                        panic!("{what}: {result:?}");
                    };
                    assert_eq!(field(&error), case.wrong, "{what}");
                    let trace = &w.device.trace()[from..];
                    assert_eq!(mutations(trace), 0, "{what}");
                    most = most.max(trace.len());
                    check_stopped(w, &what);
                });
                count += 1;
            }
        }
    }
    println!("COUNTERS,committed={count},most reads={most}");
}

#[test]
fn an_anchor_that_counts_a_file_as_a_directory_stops_the_group() {
    stops(&anchors());
}

#[test]
fn a_directory_that_gets_empty_with_a_link_stops_the_group() {
    stops(&emptied());
}

#[test]
fn an_empty_directory_with_a_link_stops_the_group() {
    stops(&empty());
}

/// The same, staged by the caller only. The operation fails, the group goes
/// on, and the plan is lost only if the operation had begun to change it.
#[test]
fn wrong_counters_of_a_plan_stay_in_the_plan() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    for case in all() {
        let image = (case.plant)(&ctx).image(&new);
        let ((), after) = on(&image, &ctx, ORDERS[0], |w| {
            let twice = [case.op.clone(), case.op.clone()];
            let from = w.device.trace().len();
            let results = planned(w, &[&*case.damage], &twice);
            let what = case.what;
            assert_eq!(mutations(&w.device.trace()[from..]), 0);
            let [Err(first), Err(second)] = &results[..] else {
                panic!("{what}: {results:?}");
            };
            assert!(
                matches!(first, NameError::View(ViewError::Structure(_))),
                "{what}: {first:?}"
            );
            assert_eq!(field(first), case.wrong, "{what}");
            match case.when {
                When::First => assert_eq!(second, first, "{what}"),
                When::Emptied => {
                    assert_eq!(second, &NameError::Plan(PlanError::Unfinished), "{what}")
                }
            }
            let missing = Op::Unlink(5, b("z"));
            let next = if case.op == missing {
                Op::Create(5, b("z"))
            } else {
                case.op
            };
            check_usable(w, &next, what);
        });
        recovered(&after, &ctx);
    }
}

/// Where the damage is when an operation meets it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    /// Committed, in pins.
    Pins,
    /// Committed and written to the home blocks by a checkpoint.
    Homes,
    /// Staged by the caller, over a sound group.
    Plan,
}

/// The outcome of a refused operation with one failing read, or with none.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refusal {
    /// The damage was found, after this many reads.
    Found(usize),
    /// The read failed. The same plan gave the answer afterwards.
    Repeated,
    /// The read failed behind the first change. A new plan gave the answer.
    Anew,
}

/// Run the case once. `fail` is the read of the operation that fails.
fn refuse(case: &Case, place: Place, fail: Option<usize>) -> Refusal {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let image = (case.plant)(&ctx).image(&new);
    let what = format!("{} {place:?} {fail:?}", case.what);
    let committed = place != Place::Plan;
    let (refusal, _) = on(&image, &ctx, ORDERS[0], |w| {
        if committed {
            commit(w, &*case.damage, place == Place::Homes);
        }
        let edit: Edit<'_> = if committed {
            &same_anchor
        } else {
            &*case.damage
        };
        let mut sheets = Sheets::new(250, 64);
        let writer = &*w.writer;
        let need = Need::images(20);
        let begun = w.ledger.begin(w.device, writer, sheets.storage(), &need);
        let mut plan = begun.unwrap();
        let mut ns = Namespace {
            device: &mut *w.device,
            writer,
            ledger: &mut *w.ledger,
            work: &mut *w.work,
            is_open: &|_| false,
            counts: Default::default(),
        };
        edit(&mut ns, &mut plan);
        let from = ns.device.trace().len();
        if let Some(at) = fail {
            let fault = Fault::Io(Edge::Before);
            ns.device.inject_at(from + at, fault).unwrap();
        }
        let first = apply(&mut ns, &mut plan, &case.op, 5).unwrap_err();
        let trace = &ns.device.trace()[from..];
        let reads = trace.len();
        assert!(trace.iter().all(|op| matches!(op, Operation::Read(_))));
        let (last, refusal) = if let Some(at) = fail {
            // The operation ends at this very read and decides nothing.
            assert_eq!(reads, at + 1, "{what}");
            let Operation::Read(home) = trace[at] else {
                unreachable!()
            };
            let error = SimError::InjectedIo;
            let read = ViewError::Read { block: home, error };
            assert_eq!(first, NameError::View(read), "{what}");
            assert!(!writer.is_stopped(), "{what}");
            let second = apply(&mut ns, &mut plan, &case.op, 5).unwrap_err();
            w.ledger.abort(plan);
            if second == NameError::Plan(PlanError::Unfinished) {
                assert_eq!(case.when, When::Emptied, "{what}");
                assert!(!w.writer.is_stopped(), "{what}");
                let next = planned(w, &[edit], std::slice::from_ref(&case.op)).remove(0);
                (next.unwrap_err(), Refusal::Anew)
            } else {
                (second, Refusal::Repeated)
            }
        } else {
            w.ledger.abort(plan);
            (first, Refusal::Found(reads))
        };
        assert!(
            matches!(last, NameError::View(ViewError::Structure(_))),
            "{what}: {last:?}"
        );
        assert_eq!(field(&last), case.wrong, "{what}");
        assert_eq!(mutations(&w.device.trace()[from..]), 0, "{what}");
        assert_eq!(w.writer.is_stopped(), committed, "{what}");
        if committed {
            check_stopped(w, &what);
        } else {
            w.make(Op::Create(1, b("later")));
            w.checkpoint();
        }
        refusal
    });
    refusal
}

/// Each read of a refused operation fails once, for each place of the damage.
/// The number of reads differs between them, so each has its own count from a
/// run without a fault. A failed read decides nothing, and the next try gives
/// the answer.
#[test]
fn failed_reads_leave_wrong_counters_open() {
    let cases = all();
    for place in [Place::Pins, Place::Homes, Place::Plan] {
        let (mut reads, mut again, mut anew) = (0, 0, 0);
        for case in &cases {
            let Refusal::Found(count) = refuse(case, place, None) else {
                unreachable!()
            };
            assert!(count > 0, "{}", case.what);
            println!("READS|{}|{place:?}|{count}", case.what);
            for at in 0..count {
                match refuse(case, place, Some(at)) {
                    Refusal::Repeated => again += 1,
                    Refusal::Anew => anew += 1,
                    found @ Refusal::Found(_) => panic!("{found:?}"),
                }
            }
            reads += count;
        }
        println!(
            "COUNTERS,failed reads,{place:?},cases={},reads={reads},repeated in the plan={again},in a new plan={anew}",
            cases.len()
        );
        assert_eq!(again + anew, reads);
        assert!(again > 0 && anew > 0);
    }
}

/// The same operations on sound groups: commit, checkpoint and recovery. The
/// checker recounts links and the anchor from the raw blocks.
#[test]
fn sound_counters_pass_every_check() {
    for order in ORDERS {
        let (new, ctx) = fresh(200, order);
        for case in all() {
            if case.op == Op::Unlink(5, b("z")) {
                continue;
            }
            let plant = (case.plant)(&ctx);
            let next = plant.next_inode;
            let image = plant.image(&new);
            let (state, pinned) = on(&image, &ctx, order, |w| {
                // Beside an edit of the caller, in a plan that is dropped, and
                // then committed alone.
                let expected = match case.op {
                    Op::Create(..) | Op::Mkdir(..) => Done::New(next),
                    _ => Done::Changed,
                };
                let result = planned(w, &[&same_anchor], std::slice::from_ref(&case.op));
                assert_eq!(result, [Ok(expected)], "{}", case.what);
                assert_eq!(w.run(&case.op), Ok(expected), "{}", case.what);
                w.state()
            });
            assert_eq!(recovered(&pinned, &ctx).0, state, "{}", case.what);
            let (_, home) = on(&image, &ctx, order, |w| {
                w.clock = 100;
                w.run(&case.op).unwrap();
                w.checkpoint();
            });
            assert_eq!(recovered(&home, &ctx).0, state, "{}", case.what);
        }
    }
}

/// Lookups and listings refuse such a directory, too. Without a plan the
/// damage is committed.
#[test]
fn reading_an_empty_directory_checks_its_links() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let image = mixed(&ctx).image(&new);
    let mut asked = 0;
    for bad in [false, true] {
        for question in 0..4 {
            on(&image, &ctx, ORDERS[0], |w| {
                if bad {
                    commit(w, &*links(5, 3), question % 2 == 0);
                }
                let mut work = std::mem::take(&mut w.work);
                let mut view = w.view();
                let error = match question {
                    0 => lookup_name(&mut view, 4, b"d", &mut work).err(),
                    1 => lookup_name(&mut view, 5, b".", &mut work).err(),
                    2 => lookup_name(&mut view, 5, b"z", &mut work).err(),
                    _ => read_directory(&mut view, 5, 0, &mut work, |_| true).err(),
                };
                assert_eq!(error.map(|e| field(&e)), bad.then_some(Field::LinkCount));
                assert_eq!(w.writer.is_stopped(), bad);
                asked += 1;
            });
        }
    }
    assert_eq!(asked, 8);
}

/// A directory record without links is no live directory. META2c.4 gives it a
/// meaning. Until then it is not found, which is no damage by itself.
#[test]
fn a_directory_without_links_is_not_judged() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let mut plant = mixed(&ctx);
    // `/a/b/c/d` loses its name and its links.
    let lines = &mut plant.dirs.get_mut(&4).unwrap().0;
    lines.retain(|l| l.3 != b"d");
    let count = lines.len();
    plant.dirs.get_mut(&4).unwrap().1 = packed(count, count);
    plant.count_links();
    plant.inodes.get_mut(&5).unwrap().links = 0;
    let image = plant.image(&new);
    on(&image, &ctx, ORDERS[0], |w| {
        for op in [
            Op::Create(5, b("z")),
            Op::Unlink(5, b("z")),
            mv(1, "x", 5, "z"),
        ] {
            let edits: [&[Edit<'_>]; 2] = [&[], &[&same_anchor]];
            for edits in edits {
                let result = planned(w, edits, std::slice::from_ref(&op)).remove(0);
                assert_eq!(result, Err(NameError::NotFound));
            }
        }
        assert!(!w.writer.is_stopped());
        // The rest of the group works, and its parent can be emptied.
        assert_eq!(w.run(&Op::Unlink(4, b("f"))), Ok(Done::Changed));
        assert_eq!(w.run(&Op::Rmdir(3, b("c"))), Ok(Done::Changed));
        let mut page = [0; 4096];
        let id = InodeId {
            group: 1,
            number: 5,
        };
        let mut view = w.view();
        let record = astrafs_core::format2::names::inode(&mut view, id.number, &mut page);
        assert_eq!(record.unwrap().unwrap().links, 0);
        w.checkpoint();
    });
}

const DIRS: u64 = 500;

/// The root with [`DIRS`] empty directories, then `files` empty files.
fn wide(ctx: &Context, files: u64) -> Plant {
    let mut plant = Plant::new(ctx, 0);
    let mut lines = Vec::new();
    for i in 2..DIRS + 2 + files {
        let kind = if i < DIRS + 2 {
            plant.add_dir(i, 1);
            4
        } else {
            plant.add_file(i);
            8
        };
        lines.push((plant.key(&name(i, 8), 0), i, kind, name(i, 8)));
    }
    lines.sort_unstable();
    let count = lines.len();
    plant.dirs.insert(1, (lines, packed(count, 100)));
    plant.inode_plot = packed(count + 1, 15);
    plant.next_inode = DIRS + 2 + files;
    plant.count_links();
    plant
}

/// All committed inodes are directories, and rightly counted so. A file that
/// only the plan has is no evidence against that.
#[test]
fn a_planned_file_is_no_evidence_against_the_group() {
    let (new, ctx) = fresh(2_000, ORDERS[0]);
    let image = wide(&ctx, 0).image(&new);
    let too_many = edit_anchor(|a| a.directories = a.inodes);
    let file: Edit<'_> = &|ns, plan| {
        apply(ns, plan, &Op::Create(1, b("x")), 5).unwrap();
    };
    let op = Op::Unlink(1, b("x"));
    let ((), after) = on(&image, &ctx, ORDERS[0], |w| {
        let result = planned(w, &[file, &too_many], std::slice::from_ref(&op)).remove(0);
        assert_eq!(field(&result.unwrap_err()), Field::Directories);
        w.run(&Op::Create(1, b("x"))).unwrap();
        check_usable(w, &op, "directories only");
    });
    recovered(&after, &ctx);
}

/// An inode tree of more blocks than a recount reads, with only directories in
/// them. The file that goes is the evidence. A sound group is not blamed.
#[test]
fn the_removed_file_is_evidence_in_a_large_tree() {
    let (new, ctx) = fresh(2_000, ORDERS[0]);
    let image = wide(&ctx, 2).image(&new);
    let (one, two) = (name(DIRS + 2, 8), name(DIRS + 3, 8));
    let too_many = edit_anchor(|a| a.directories = a.inodes);
    for op in [
        Op::Unlink(1, one.clone()),
        Op::Rename(1, one.clone(), 1, two.clone(), true),
    ] {
        for home in [false, true] {
            on(&image, &ctx, ORDERS[0], |w| {
                commit(w, &too_many, home);
                let from = w.device.trace().len();
                let result = planned(w, &[&same_anchor], std::slice::from_ref(&op)).remove(0);
                println!(
                    "COUNTERS,large tree,reads={}",
                    w.device.trace().len() - from
                );
                assert_eq!(field(&result.unwrap_err()), Field::Directories);
                check_stopped(w, "large tree");
            });
        }
        let ((), after) = on(&image, &ctx, ORDERS[0], |w| {
            let result = planned(w, &[&too_many], std::slice::from_ref(&op)).remove(0);
            assert_eq!(field(&result.unwrap_err()), Field::Directories);
            check_usable(w, &op, "large tree");
        });
        recovered(&after, &ctx);
    }
}

/// The first removal is right by itself and the second shows the wrong count.
#[test]
fn a_wrong_counter_shows_after_the_second_removal() {
    let (new, ctx) = fresh(200, ORDERS[0]);
    let image = mixed(&ctx).image(&new);
    // Four files count as two, and a directory with a subdirectory too many
    // loses both of its names.
    let cases: [(OwnEdit, [Op; 3], Field); 2] = [
        (
            Box::new(edit_anchor(|a| a.directories = 10)),
            [
                Op::Unlink(1, b("x")),
                Op::Unlink(1, b("y")),
                Op::Unlink(4, b("f")),
            ],
            Field::Directories,
        ),
        (
            links(4, 4),
            [
                Op::Unlink(4, b("f")),
                Op::Create(1, b("z")),
                Op::Rmdir(4, b("d")),
            ],
            Field::LinkCount,
        ),
    ];
    for (damage, ops, wrong) in &cases {
        for edits in [&[][..], &[&same_anchor as Edit<'_>][..]] {
            on(&image, &ctx, ORDERS[0], |w| {
                commit(w, &**damage, false);
                let results = planned(w, edits, ops);
                assert!(results[0].is_ok() && results[1].is_ok(), "{results:?}");
                assert_eq!(field(results[2].as_ref().unwrap_err()), *wrong);
                check_stopped(w, "third");
            });
        }
    }
}
