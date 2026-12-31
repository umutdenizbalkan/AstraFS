// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The stack of the namespace operations in bytes (AFS-KCORE1a). `costs::stack_use` has a
//! limit for the same cases in whole KiB, from a harness that stays as it is. Both measure
//! one operation on an open plan. The commit is not part of it:
//! `format2_resume/stacks.rs` has that.

use crate::{
    before::{self, Act, Told, ready, scenes},
    crash::{cases, prepared},
    deep::{full_paths, two_chains},
    desk::Sheets,
    refusals::{broken, nested},
    review::{Edit, Fail, field, poked, staged, unrelated},
    stack,
    world::{ORDERS, Op, State, apply, fresh, on},
};
use astrafs_core::format2::{
    Context,
    alloc::{Need, PlanError},
    mkfs::Integrity,
    names::NameError,
    namespace::Namespace,
    view::ViewError,
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError};

/// What any operation on names takes, from its call to its result, with everything below. This
/// is the target of KCORE1d for a chain of calls. Before it the most was 17,379 bytes with
/// Rust 1.97 and 17,226 with 1.101, and 15,408 and 15,264 without the failures.
const OPERATIONS: usize = 4_096;

#[test]
fn stack_use_in_bytes() {
    let used = stack::measure("stacks::child");
    // 15,165 with Rust 1.97 and 14,976 with 1.101 before KCORE1d.
    stack::assert_within(used, OPERATIONS);
}

#[test]
fn child() {
    if !stack::is_child() {
        return;
    }
    for case in cases() {
        let (image, ctx) = prepared(&case, ORDERS[0]);
        on(&image, &ctx, ORDERS[0], |w| {
            let mut sheets = Sheets::new(250, 64);
            let writer = &*w.writer;
            let need = Need::default();
            let mut plan = w
                .ledger
                .begin(w.device, writer, sheets.storage(), &need)
                .unwrap();
            let (device, ledger, work) = (&mut *w.device, &mut *w.ledger, &mut *w.work);
            stack::on_thread(|| {
                let mut ns = Namespace {
                    device: &mut *device,
                    writer,
                    ledger: &mut *ledger,
                    work: &mut *work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                apply(&mut ns, &mut plan, &case.op, 5).unwrap();
            });
            w.ledger.abort(plan);
        });
    }
}

/// What comes before each of the cases above: to open a plan with the largest reservation, in
/// a group whose summaries nobody has counted yet, and in one where they are known.
#[test]
fn stack_use_of_a_new_plan() {
    let used = stack::measure("stacks::plan_child");
    // 2,448 with Rust 1.97 and 2,205 with 1.101 before KCORE1d.
    stack::assert_within(used, 2_780);
}

#[test]
fn plan_child() {
    if !stack::is_child() {
        return;
    }
    let (image, ctx) = fresh(200, ORDERS[0]);
    on(&image, &ctx, ORDERS[0], |w| {
        for _ in 0..2 {
            let mut sheets = Sheets::new(250, 64);
            let writer = &*w.writer;
            let (device, ledger) = (&mut *w.device, &mut *w.ledger);
            let mut storage = Some(sheets.storage());
            let mut begun = None;
            stack::on_thread(|| {
                let storage = storage.take().unwrap();
                begun = Some(ledger.begin(&mut *device, writer, storage, &Need::images(54)));
            });
            // A child that leaves the call out has no plan.
            if let Some(plan) = begun {
                w.ledger.abort(plan.unwrap());
            }
        }
    });
}

/// One call on an open plan, on a thread with some of its stack taken.
struct Call<'c> {
    image: &'c Image,
    ctx: &'c Context,
    /// What the plan has done before, on the large stack.
    acts: &'c [Act],
    edit: Option<Edit<'c>>,
    /// The read of the call that fails.
    fail: Option<usize>,
}

impl<'c> Call<'c> {
    fn new(image: &'c Image, ctx: &'c Context) -> Self {
        Self {
            image,
            ctx,
            acts: &[],
            edit: None,
            fail: None,
        }
    }

    /// Give the result, the number of reads and whether the group has stopped to `check`. A
    /// child that leaves the call out has no result to check.
    fn run(&self, act: &Act, check: impl FnOnce(Result<Told, Fail>, usize, bool)) {
        on(self.image, self.ctx, ORDERS[0], |w| {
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
            for act in self.acts {
                before::act(&mut ns, &mut plan, act).unwrap();
            }
            if let Some(edit) = self.edit {
                edit(&mut ns, &mut plan);
            }
            let from = w.device.trace().len();
            if let Some(n) = self.fail {
                let fault = Fault::Io(Edge::Before);
                w.device.inject_at(from + n, fault).unwrap();
            }
            let mut result = None;
            let (device, ledger, work) = (&mut *w.device, &mut *w.ledger, &mut *w.work);
            stack::on_thread(|| {
                let mut ns = Namespace {
                    device: &mut *device,
                    writer,
                    ledger: &mut *ledger,
                    work: &mut *work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                result = Some(before::act(&mut ns, &mut plan, act));
            });
            let reads = w.device.trace().len() - from;
            w.ledger.abort(plan);
            if let Some(result) = result {
                check(result, reads, writer.is_stopped());
            }
        });
    }
}

/// Each call of all scenes: link, both removals, all renames, files without names, attributes,
/// lookups and refusals.
#[test]
fn stack_use_of_every_operation() {
    let used = stack::measure("stacks::every_child");
    stack::assert_within(used, OPERATIONS);
}

#[test]
fn every_child() {
    if !stack::is_child() {
        return;
    }
    for scene in scenes() {
        let (image, ctx) = ready(&scene, Integrity::Off, ORDERS[0]);
        let refused = scene.what == "refusals";
        for (i, act) in scene.acts.iter().enumerate() {
            let mut call = Call::new(&image, &ctx);
            if !refused {
                call.acts = &scene.acts[..i];
            }
            call.run(act, |result, _, stopped| {
                let what = format!("{}, {act:?}: {result:?}", scene.what);
                match result {
                    Ok(Told::Name(found)) => {
                        assert_eq!(found.is_some(), !refused && i < 5, "{what}")
                    }
                    result => assert_eq!(result.is_err(), refused, "{what}"),
                }
                assert!(!stopped, "{what}");
            });
        }
    }
}

/// The tallest trees: every block of both paths splits, a ninth level is refused, and both
/// trees collapse. A replacement needs both paths at the same time.
#[test]
fn stack_use_of_deep_operations() {
    let used = stack::measure("stacks::deep_child");
    stack::assert_within(used, OPERATIONS);
}

#[test]
fn deep_child() {
    if !stack::is_child() {
        return;
    }
    for level in [6, 7] {
        let (image, ctx, next) = full_paths(level);
        for op in [
            Op::Create(1, next.clone()),
            Op::Mkdir(1, next.clone()),
            Op::Link(2, 1, next.clone()),
        ] {
            Call::new(&image, &ctx).run(&Act::Name(op), |result, reads, stopped| {
                match level {
                    7 => assert_eq!(result.unwrap_err(), NameError::Height),
                    // The link needs the path of an inode and that of the name.
                    _ => assert!(result.is_ok() && reads >= 14, "{result:?} {reads}"),
                }
                assert!(!stopped);
            });
        }
    }
    let (image, ctx, [low, high]) = two_chains(7);
    let replace = Op::Rename(1, low, 1, high.clone(), true);
    let unlink = Op::Unlink(1, high);
    for act in [
        Act::Name(unlink.clone()),
        Act::Name(replace.clone()),
        Act::Open(replace, vec![3]),
        Act::Open(unlink, vec![3]),
    ] {
        Call::new(&image, &ctx).run(&act, |result, reads, stopped| {
            assert!(result.is_ok() && reads >= 24 && !stopped, "{result:?}");
        });
    }
}

/// Failed reads in deep trees, committed damage that shows beside an unrelated edit of the
/// plan, and mistakes that only the plan has made.
#[test]
fn stack_use_of_failures() {
    let used = stack::measure("stacks::failure_child");
    stack::assert_within(used, OPERATIONS);
}

#[test]
fn failure_child() {
    if !stack::is_child() {
        return;
    }
    let (image, ctx, [low, high]) = two_chains(5);
    for act in [
        Act::Name(Op::Create(1, b"new".to_vec())),
        Act::Name(Op::Unlink(1, high.clone())),
        Act::Open(Op::Rename(1, low, 1, high, true), vec![3]),
    ] {
        for n in [0, 3, 8, 13] {
            let mut call = Call::new(&image, &ctx);
            call.fail = Some(n);
            call.run(&act, |result, reads, stopped| {
                assert_eq!(reads, n + 1);
                assert!(
                    matches!(
                        result,
                        Err(NameError::View(ViewError::Read { .. })
                            | NameError::Plan(PlanError::View(ViewError::Read { .. })))
                    ),
                    "{result:?}"
                );
                assert!(!stopped);
            });
        }
    }
    let (new, ctx) = fresh(200, ORDERS[0]);
    let mut damaged = broken(&ctx);
    damaged.extend(poked(&ctx));
    let edits = unrelated(&ctx);
    for (what, image, op, wrong) in damaged {
        let act = Act::Name(op);
        let mut asked = 0;
        for edit in [None, Some(&*edits[1].1)] {
            let mut call = Call::new(&image, &ctx);
            call.edit = edit;
            call.run(&act, |result, reads, stopped| {
                assert_eq!(field(&result.unwrap_err()), wrong, "{what}");
                assert!(stopped, "{what}");
                asked = reads;
            });
        }
        // The last read is one of the search for the source.
        if asked > 0 {
            let mut call = Call::new(&image, &ctx);
            call.edit = Some(&*edits[1].1);
            call.fail = Some(asked - 1);
            call.run(&act, |result, _, stopped| {
                assert!(result.is_err() && !stopped, "{what}: {result:?}");
            });
        }
    }
    let image = nested(&ctx).image(&new);
    for (what, edit, op, wrong) in staged() {
        let mut call = Call::new(&image, &ctx);
        call.edit = Some(&*edit);
        call.run(&Act::Name(op), |result, _, stopped| {
            assert_eq!(field(&result.unwrap_err()), wrong, "{what}");
            assert!(!stopped, "{what}");
        });
    }
}

/// Which attempt runs on the thread with less stack. The other one has all it wants.
#[derive(Clone, Copy, PartialEq)]
enum Measured {
    Neither,
    First,
    Again,
}

/// One attempt, and what it did to the device and the group.
#[derive(Debug)]
struct Attempt {
    result: Result<Told, Fail>,
    reads: Vec<u64>,
    stopped: bool,
}

impl Attempt {
    /// An earlier attempt failed between its changes, so nothing was tried.
    fn unfinished(&self) -> bool {
        let refused = NameError::Plan(PlanError::Unfinished);
        self.result.as_ref().is_err_and(|e| *e == refused)
    }
}

/// What the two attempts of one plan have left.
struct Tries {
    first: Attempt,
    /// There is none after an attempt that succeeds, or that stops the group.
    again: Option<Attempt>,
    /// The state after a commit of the plan, or why it cannot have one. `None` without a try.
    end: Option<Result<State, PlanError<SimError>>>,
}

/// `act` in a plan with the edit, where read `fail` fails, and again in the same plan. The
/// device, the writer and the working memory are the same, too. Only the calls are measured.
/// `None` if the child is idle.
fn twice(
    (image, ctx): (&Image, &Context),
    edit: Option<Edit<'_>>,
    act: &Act,
    fail: Option<usize>,
    measured: Measured,
) -> Option<Tries> {
    let ((tries, end), _) = on(image, ctx, ORDERS[0], |w| {
        let mut sheets = Sheets::new(250, 64);
        let writer = &*w.writer;
        let need = Need::images(20);
        let begun = w.ledger.begin(w.device, writer, sheets.storage(), &need);
        let mut plan = begun.unwrap();
        let mut attempt = |edit: Option<Edit<'_>>, fail: Option<usize>, small: bool| {
            let mut ns = Namespace {
                device: &mut *w.device,
                writer,
                ledger: &mut *w.ledger,
                work: &mut *w.work,
                is_open: &|_| false,
                counts: Default::default(),
            };
            if let Some(edit) = edit {
                edit(&mut ns, &mut plan);
            }
            let from = w.device.trace().len();
            if let Some(n) = fail {
                let fault = Fault::Io(Edge::Before);
                w.device.inject_at(from + n, fault).unwrap();
            }
            let mut result = None;
            let (device, ledger, work) = (&mut *w.device, &mut *w.ledger, &mut *w.work);
            let mut call = || {
                let mut ns = Namespace {
                    device: &mut *device,
                    writer,
                    ledger: &mut *ledger,
                    work: &mut *work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                result = Some(before::act(&mut ns, &mut plan, act));
            };
            if small {
                stack::on_thread(call);
            } else {
                call();
            }
            let reads = w.device.trace()[from..].iter().map(|o| match o {
                Operation::Read(block) => *block,
                other => panic!("{other:?}"),
            });
            let (reads, stopped) = (reads.collect(), writer.is_stopped());
            result.map(|result| Attempt {
                result,
                reads,
                stopped,
            })
        };
        let first = attempt(edit, fail, measured == Measured::First);
        let failed = |a: &Attempt| a.result.is_err() && !a.stopped;
        let again = first
            .as_ref()
            .is_some_and(failed)
            .then(|| attempt(None, None, measured == Measured::Again));
        // A check that did not run has no result. An idle child has none by intent.
        let tries = first.zip(again.map_or(Some(None), |a| a.map(Some)));
        assert_eq!(
            tries.is_none(),
            measured != Measured::Neither && stack::is_idle()
        );
        // A plan whose own mistake was refused still has the edit with the mistake.
        let last = tries
            .as_ref()
            .map(|(first, again)| again.as_ref().unwrap_or(first));
        let mistaken = last.is_some_and(|a| a.result.is_err() && !a.stopped && !a.unfinished());
        let end = (!mistaken).then(|| {
            w.ledger
                .commit(w.device, w.writer, &mut plan, &[], ORDERS[0])
                .map(|_| ())
        });
        w.ledger.abort(plan);
        (tries, end.map(|done| done.map(|()| w.state())))
    });
    tries.map(|(first, again)| Tries { first, again, end })
}

/// How often each way through [`retries`] was taken. An attempt or a branch that is missing
/// changes one of them.
#[derive(Debug, Default, PartialEq)]
struct Ways {
    /// Reads of a healthy group that failed once, and then the operation succeeded.
    done: usize,
    /// The first attempt had changed the plan, so there is no second one in it.
    unfinished: usize,
    /// The same when the read was one of the committed state.
    dropped: usize,
    /// The committed state could not be asked, and then it had the damage.
    damaged: usize,
    /// The same with a mistake that only the plan has.
    local: usize,
}

/// Failed reads and the same call again. Returns `None` in an idle child.
fn retries(measured: Measured) -> Option<Ways> {
    let mut ways = Ways::default();
    let unread = |a: &Attempt, n: usize, reads: &[u64], what: &str| {
        // The same way up to the read, and nothing after it. The group and the plan go on.
        assert_eq!(a.reads, reads[..=n], "{what}");
        let error = ViewError::Read {
            block: reads[n],
            error: SimError::InjectedIo,
        };
        match a.result.as_ref().unwrap_err() {
            NameError::View(e) | NameError::Plan(PlanError::View(e)) => {
                assert_eq!(*e, error, "{what}")
            }
            other => panic!("{what}: {other:?}"),
        }
        assert!(!a.stopped, "{what}");
    };

    // Any read of an operation on tall trees, in a healthy group.
    let (image, ctx, [low, high]) = two_chains(5);
    let (split, split_ctx, next) = full_paths(6);
    for (at, act) in [
        ((&image, &ctx), Act::Name(Op::Create(1, b"new".to_vec()))),
        ((&image, &ctx), Act::Name(Op::Unlink(1, high.clone()))),
        (
            (&image, &ctx),
            Act::Open(Op::Rename(1, low, 1, high, true), vec![3]),
        ),
        ((&split, &split_ctx), Act::Name(Op::Create(1, next))),
    ] {
        let sound = twice(at, None, &act, None, Measured::Neither).unwrap();
        assert!(sound.first.result.is_ok() && sound.again.is_none());
        for n in 0..sound.first.reads.len() {
            let what = format!("{act:?}, read {n}");
            let tries = twice(at, None, &act, Some(n), measured)?;
            unread(&tries.first, n, &sound.first.reads, &what);
            let again = tries.again.unwrap();
            assert!(!again.stopped, "{what}");
            if again.unfinished() {
                assert!(again.reads.is_empty(), "{what}");
                assert_eq!(tries.end, Some(Err(PlanError::Unfinished)), "{what}");
                ways.unfinished += 1;
                continue;
            }
            let results = [&again, &sound.first].map(|a| format!("{:?}", a.result));
            assert_eq!(results[0], results[1], "{what}");
            assert_eq!(tries.end, sound.end, "{what}");
            ways.done += 1;
        }
    }

    // The plan has another version of `own`, so an operation in it does not read that
    // block. Whoever does asks the committed state.
    let (new, ctx) = fresh(200, ORDERS[0]);
    let healthy = nested(&ctx).image(&new);
    let mut root = 0;
    on(&healthy, &ctx, ORDERS[0], |w| {
        root = w.view().anchor(&mut [0; 4096]).unwrap().inode_root;
    });
    let edits = unrelated(&ctx);
    let mut damaged = broken(&ctx);
    damaged.extend(poked(&ctx));
    for (what, image, op, wrong) in damaged {
        let (at, edit, act) = ((&image, &ctx), Some(&*edits[1].1), Act::Name(op));
        // The same edit and operation without damage ask nobody.
        let sound = twice((&healthy, &ctx), edit, &act, None, Measured::Neither).unwrap();
        assert!(
            sound.first.result.is_ok() && matches!(sound.end, Some(Ok(_))),
            "{what}"
        );
        assert!(!sound.first.reads.contains(&root), "{what}");
        // Without the failed read the damage stops the group at once.
        let all = twice(at, edit, &act, None, Measured::Neither)
            .unwrap()
            .first;
        assert_eq!(field(all.result.as_ref().unwrap_err()), wrong, "{what}");
        assert!(all.stopped, "{what}");
        let asked = |n: &usize| all.reads[*n] == root;
        assert!((0..all.reads.len()).any(|n| asked(&n)), "{what}");
        for n in (0..all.reads.len()).filter(asked) {
            let what = format!("{what}, read {n}");
            let tries = twice(at, edit, &act, Some(n), measured)?;
            unread(&tries.first, n, &all.reads, &what);
            let again = tries.again.unwrap();
            if again.unfinished() {
                assert!(again.reads.is_empty() && !again.stopped, "{what}");
                assert_eq!(tries.end, Some(Err(PlanError::Unfinished)), "{what}");
                ways.dropped += 1;
                continue;
            }
            assert_eq!(
                again.result.as_ref().unwrap_err(),
                all.result.as_ref().unwrap_err()
            );
            assert!(again.reads.contains(&root) && again.stopped, "{what}");
            assert!(matches!(tries.end, Some(Err(_))), "{what}");
            ways.damaged += 1;
        }
    }
    for (what, edit, op, wrong) in staged() {
        let (at, edit, act) = ((&healthy, &ctx), Some(&*edit), Act::Name(op));
        let own = if what.starts_with("counted") {
            ctx.group.start()
        } else {
            root
        };
        let all = twice(at, edit, &act, None, Measured::Neither).unwrap();
        for a in [&all.first, all.again.as_ref().unwrap()] {
            assert!(!a.stopped, "{what}");
        }
        let all = all.first;
        assert_eq!(field(all.result.as_ref().unwrap_err()), wrong, "{what}");
        let asked = |n: &usize| all.reads[*n] == own;
        assert!((0..all.reads.len()).any(|n| asked(&n)), "{what}");
        for n in (0..all.reads.len()).filter(asked) {
            let what = format!("{what}, read {n}");
            let tries = twice(at, edit, &act, Some(n), measured)?;
            unread(&tries.first, n, &all.reads, &what);
            let again = tries.again.unwrap();
            assert!(!again.stopped, "{what}");
            if again.unfinished() {
                assert!(again.reads.is_empty(), "{what}");
                ways.dropped += 1;
                continue;
            }
            assert_eq!(
                again.result.as_ref().unwrap_err(),
                all.result.as_ref().unwrap_err()
            );
            assert!(again.reads.contains(&own) && tries.end.is_none(), "{what}");
            ways.local += 1;
        }
    }
    Some(ways)
}

fn all_ways() -> Ways {
    Ways {
        done: 127,
        unfinished: 100,
        dropped: 4,
        damaged: 21,
        local: 11,
    }
}

/// The answers of [`retries`], in any build.
#[test]
fn a_failed_read_can_be_tried_again() {
    assert_eq!(retries(Measured::Neither), Some(all_ways()));
}

/// The attempt whose read fails, and the next one in the same plan, each for itself.
#[test]
fn stack_use_of_failed_reads() {
    let used = stack::measure("stacks::failed_read_child");
    stack::assert_within(used, OPERATIONS);
}

#[test]
fn stack_use_of_retries() {
    let used = stack::measure("stacks::retry_child");
    stack::assert_within(used, OPERATIONS);
}

#[test]
fn failed_read_child() {
    if stack::is_child() {
        let ways = retries(Measured::First);
        assert_eq!(ways, (!stack::is_idle()).then(all_ways));
    }
}

#[test]
fn retry_child() {
    if stack::is_child() {
        let ways = retries(Measured::Again);
        assert_eq!(ways, (!stack::is_idle()).then(all_ways));
    }
}
