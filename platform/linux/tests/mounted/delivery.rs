// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! AFS-LINUX2 error delivery. Each fault fires once in the lower
//! filesystem, so a retry would succeed. Recovery is predicted from the
//! durable bytes before AstraFS reads them, then checked on fresh copies.
use super::lower::{self, Barrier, Call, Fault, Lower, Outcome, Record, Region};
use super::*;
use astrafs_core::{
    BLOCK_SIZE, InodeId, InodeKind,
    fs::{Access, FileSystem},
    journal::{CheckReport, MAX_UPDATES},
};
use astrafs_linux::{GroupVolume, Image, Workspace};
use nix::libc::{EIO, ENOSPC};
use std::{collections::BTreeMap, io};

const ROOT: InodeId = InodeId::ROOT;
type Fs<'d, 'a> = FileSystem<'d, 'a, Image, MAX_UPDATES>;
/// Root ID and name to contents.
type Files = BTreeMap<(u32, Vec<u8>), Vec<u8>>;

fn errno<T>(result: &io::Result<T>) -> Option<i32> {
    result.as_ref().err().map(|e| e.raw_os_error().unwrap())
}

/// Open every root of a private image for writing. A pending commit is
/// replayed first. Grouped volumes use one claim and fresh workspaces.
fn edit(path: &Path, regions: &[Region], mut visit: impl FnMut(u32, &mut Fs<'_, '_>)) {
    if regions.len() == 1 {
        let mut image = Image::open(path).unwrap();
        let mut work = Workspace::default();
        visit(1, &mut work.reopen(&mut image).unwrap());
    } else {
        let volume = GroupVolume::open(path).unwrap();
        let ids: Vec<_> = regions.iter().map(|r| r.id).collect();
        for mut writer in volume.try_claim(&ids).unwrap() {
            let id = writer.group().id();
            let mut work = Workspace::default();
            visit(id, &mut writer.reopen(&mut work).unwrap());
        }
    }
}

/// One sparse 32 KiB file named `file` in each root, beginning `before`.
fn seed(groups: u32, blocks: u64) -> (Vec<u8>, Vec<Region>) {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("seed");
    if groups == 1 {
        astrafs_linux::format_incremental(&path, blocks, [0x4c; 16]).unwrap();
    } else {
        astrafs_linux::format_grouped(&path, blocks, [0x4d; 16], groups).unwrap();
    }
    let regions = lower::regions(&path);
    edit(&path, &regions, |_, fs| {
        let file = fs.create(ROOT, b"file", Access::Write).unwrap();
        fs.write(file, b"before").unwrap();
        fs.truncate(file, sparse::LEN as u64).unwrap();
        fs.close(file).unwrap();
    });
    (fs::read(&path).unwrap(), regions)
}

/// Apply the expected logical change to a private copy, without faults.
fn apply(bytes: &[u8], regions: &[Region], change: impl FnMut(u32, &mut Fs<'_, '_>)) -> Vec<u8> {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("reference");
    fs::write(&path, bytes).unwrap();
    edit(&path, regions, change);
    fs::read(&path).unwrap()
}

fn overwrite(fs: &mut Fs<'_, '_>, offset: u64, bytes: &[u8]) {
    let file = fs.open(ROOT, b"file", Access::Write).unwrap();
    assert_eq!(fs.write_at(file, offset, bytes).unwrap(), bytes.len());
    fs.close(file).unwrap();
}

/// Model the request the daemon receives for a small write at offset 0.
/// Writeback delivers the whole cached page, which the core may commit
/// with a different catalog generation than a partial overwrite.
fn client_write(fs: &mut Fs<'_, '_>, writeback: bool, bytes: &[u8]) {
    if !writeback {
        return overwrite(fs, 0, bytes);
    }
    let file = fs.open(ROOT, b"file", Access::Read).unwrap();
    let mut page = [0; BLOCK_SIZE];
    assert_eq!(fs.read_at(file, 0, &mut page).unwrap(), BLOCK_SIZE);
    fs.close(file).unwrap();
    page[..bytes.len()].copy_from_slice(bytes);
    overwrite(fs, 0, &page);
}

fn files(path: &Path, regions: &[Region]) -> Files {
    let mut out = BTreeMap::new();
    edit(path, regions, |id, fs| {
        let entries: Vec<_> = fs
            .entries(ROOT)
            .unwrap()
            .map(|e| (e.name().to_vec(), e.target()))
            .collect();
        for (name, target) in entries {
            let inode = fs.inode(target).unwrap();
            assert_eq!(inode.kind, InodeKind::File);
            let file = fs.open_inode(target, Access::Read).unwrap();
            let mut data = vec![0xa5; inode.size_bytes as usize];
            let mut done = 0;
            while done < data.len() {
                let n = fs.read_at(file, done as u64, &mut data[done..]).unwrap();
                assert!(n > 0, "short read before EOF");
                done += n;
            }
            fs.close(file).unwrap();
            out.insert((id, name), data);
        }
    });
    out
}

fn writes_or_flushes(trace: &[lower::Event]) -> usize {
    lower::count(trace, |c| lower::is_write(c) || lower::is_fsync(c))
}

/// Offline check through a healthy lower. The trace must show no write or
/// flush, and the durable and visible bytes must be unchanged.
fn check(bytes: &[u8], regions: &[Region]) -> Vec<CheckReport> {
    let lower = Lower::start(bytes.to_vec(), regions, false);
    let reports = astrafs_linux::fsck_volume(&lower.image()).unwrap();
    let record = lower.stop();
    assert_eq!(writes_or_flushes(&record.trace), 0, "{:?}", record.trace);
    assert!(record.stable == bytes && record.pending == bytes);
    reports
}

/// Writable reopen through a healthy lower. Every write must be flushed.
fn reopen(bytes: &[u8], regions: &[Region]) -> (Files, Record) {
    let lower = Lower::start(bytes.to_vec(), regions, false);
    let files = files(&lower.image(), regions);
    let record = lower.stop();
    assert!(
        record.stable == record.pending,
        "reopen left unflushed bytes"
    );
    (files, record)
}

/// A clean reference image, its check and its files. Reading it writes nothing.
struct View {
    reports: Vec<CheckReport>,
    files: Files,
}

fn view(bytes: &[u8], regions: &[Region]) -> View {
    let reports = check(bytes, regions);
    let (files, record) = reopen(bytes, regions);
    assert_eq!(writes_or_flushes(&record.trace), 0, "{:?}", record.trace);
    View { reports, files }
}

/// Predict each root's restart view from durable bytes alone, then check,
/// recover and reopen fresh copies. Never infer a rollback from an error.
fn verify(record: &Record, regions: &[Region], old: &View, new: &View) -> Vec<Outcome> {
    let armed = record.armed.as_deref().expect("snapshot at arming");
    let survivor = &record.stable;
    let outcomes = lower::predict(regions, armed, survivor);
    let pick = |i: usize| match outcomes[i] {
        Outcome::Old => old,
        Outcome::Redo | Outcome::Installed => new,
    };
    let checked = check(survivor, regions);
    for (i, report) in checked.iter().enumerate() {
        let mut expected = pick(i).reports[i];
        if outcomes[i] == Outcome::Redo {
            let JournalState::Clean { sequence } = expected.inspection.state else {
                panic!("reference must be clean")
            };
            let JournalState::Committed {
                sequence: pending, ..
            } = report.inspection.state
            else {
                panic!("expected a pending commit in root {}", regions[i].id)
            };
            assert_eq!(pending, sequence);
            expected.inspection.state = report.inspection.state;
        }
        assert_eq!(*report, expected, "root {}", regions[i].id);
    }
    let expected: Files = regions
        .iter()
        .enumerate()
        .flat_map(|(i, r)| {
            pick(i)
                .files
                .iter()
                .filter(move |((id, _), _)| *id == r.id)
                .map(|(k, v)| (k.clone(), v.clone()))
        })
        .collect();
    let (recovered, replay) = reopen(survivor, regions);
    assert_eq!(recovered, expected, "recovered files");
    let replayed = writes_or_flushes(&replay.trace) > 0;
    assert_eq!(replayed, outcomes.contains(&Outcome::Redo));
    let durable = replay.stable;
    let rechecked = check(&durable, regions);
    for (i, report) in rechecked.iter().enumerate() {
        assert_eq!(
            *report,
            pick(i).reports[i],
            "recovered root {}",
            regions[i].id
        );
    }
    let (again, idle) = reopen(&durable, regions);
    assert_eq!(again, expected);
    assert_eq!(writes_or_flushes(&idle.trace), 0, "second reopen wrote");
    assert!(idle.stable == durable);
    outcomes
}

/// The barrier entries of a flush event.
fn flush(event: &lower::Event) -> &[(u32, Barrier)] {
    match &event.call {
        Call::Fsync(barriers) => barriers,
        other => panic!("expected a flush, found {other:?}"),
    }
}

/// The fault fired at its intended request, after arming and before the
/// client observed the error. A caller-sync fault must follow a confirmed
/// checkpoint with no write between, and must skip the reopen fence.
fn check_injection(record: &Record, fault: Fault) -> usize {
    let at = record.injected().expect("fault fired");
    assert!(record.at("armed") < at && at < record.at("observed"));
    let event = &record.trace[at];
    match fault {
        Fault::Writeback(e) => {
            assert!(matches!(event.call, Call::Write { cached: true, .. }));
            assert_eq!(event.errno, Some(e));
        }
        Fault::Write(e) => {
            assert!(matches!(event.call, Call::Write { cached: false, .. }));
            assert_eq!(event.errno, Some(e));
        }
        Fault::Flush { group, barrier, .. } => {
            assert!(flush(event).contains(&(group, barrier)), "{event:?}");
            // Only the failing root had pending bytes.
            assert!(flush(event).iter().all(|(id, _)| *id == group));
        }
        Fault::CallerSync { group } => {
            assert!(flush(event).is_empty());
            let before = &record.trace[record.at("armed") + 1..at];
            let last = before
                .iter()
                .rposition(|e| lower::is_fsync(&e.call))
                .unwrap();
            assert!(flush(&before[last]).contains(&(group, Barrier::Checkpoint)));
            assert_eq!(before[last].errno, None);
            assert_eq!(lower::count(&before[last + 1..], lower::is_write), 0);
            // The reopen fence was an earlier clean flush that succeeded.
            assert!(
                before[..last]
                    .iter()
                    .any(|e| e.errno.is_none() && matches!(&e.call, Call::Fsync(b) if b.is_empty()))
            );
        }
        Fault::Clean => assert!(flush(event).is_empty()),
    }
    at
}

/// Later mutations and durability requests on the failed session.
fn probe(dir: &Path, file: &File) -> [(&'static str, io::Result<()>); 6] {
    [
        ("write", file.write_all_at(b"again!", 0)),
        ("fdatasync", file.sync_data()),
        ("fsync", file.sync_all()),
        ("create", File::create_new(dir.join("new")).map(drop)),
        ("truncate", file.set_len(1)),
        ("dirsync", File::open(dir).and_then(|d| d.sync_all())),
    ]
}

fn phase_message(fault: Fault) -> &'static str {
    match fault {
        Fault::Writeback(_)
        | Fault::Write(_)
        | Fault::Flush {
            barrier: Barrier::Log,
            ..
        } => "Backing I/O failed during Log. The session stopped.",
        Fault::Flush {
            barrier: Barrier::Publish,
            ..
        } => "Backing I/O failed during Publish. The commit outcome is unknown.",
        Fault::Flush {
            barrier: Barrier::Install,
            ..
        } => "Backing I/O failed during Install. The commit was already published.",
        Fault::Flush {
            barrier: Barrier::Checkpoint,
            ..
        } => "Backing I/O failed during Checkpoint. The commit was already published.",
        Fault::CallerSync { .. } => "Backing I/O failed during Sync. The session stopped.",
        Fault::Clean | Fault::Flush { .. } => unreachable!(),
    }
}

/// Exactly one phase is reported per failed root.
fn assert_phase(log: &str, expected: &str) {
    assert!(log.contains(expected), "expected {expected:?} in {log:?}");
    assert_eq!(log.matches("Backing I/O failed during").count(), 1, "{log}");
}

fn expected_outcome(fault: Fault) -> Outcome {
    match fault {
        Fault::Writeback(_) | Fault::Write(_) => Outcome::Old,
        Fault::Flush {
            barrier: Barrier::Log,
            ..
        } => Outcome::Old,
        Fault::Flush {
            barrier: Barrier::Publish,
            keep,
            ..
        } => {
            if keep {
                Outcome::Redo
            } else {
                Outcome::Old
            }
        }
        Fault::Flush { .. } => Outcome::Redo,
        Fault::CallerSync { .. } => Outcome::Installed,
        Fault::Clean => Outcome::Old,
    }
}

fn flush_fault(barrier: Barrier, keep: bool) -> Option<Fault> {
    Some(Fault::Flush {
        group: 1,
        barrier,
        keep,
    })
}

#[test]
#[ignore = "requires /dev/fuse"]
fn one_shot_faults_latch_the_session_although_a_retry_would_succeed() {
    let cases = [
        (None, false),
        (Some(Fault::Writeback(EIO)), false),
        (Some(Fault::Write(EIO)), true),
        (flush_fault(Barrier::Log, false), false),
        (flush_fault(Barrier::Publish, false), false),
        (flush_fault(Barrier::Publish, true), false),
        (flush_fault(Barrier::Publish, true), true),
        (flush_fault(Barrier::Install, false), false),
        (flush_fault(Barrier::Checkpoint, false), false),
        (Some(Fault::CallerSync { group: 1 }), false),
        (Some(Fault::CallerSync { group: 1 }), true),
    ];
    let (seed, regions) = seed(1, 96);
    for writeback in [false, true] {
        for (fault, direct) in cases {
            latch_case(&seed, &regions, writeback, fault, direct);
        }
    }
}

fn latch_case(
    seed: &[u8],
    regions: &[Region],
    writeback: bool,
    fault: Option<Fault>,
    direct: bool,
) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("mnt");
    fs::create_dir(&dir).unwrap();
    let lower = Lower::start(seed.to_vec(), regions, direct);
    let mount = Mounted::start(&lower.image(), &dir, writeback);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("file"))
        .unwrap();
    lower.arm(fault);
    let write = file.write_all_at(b"after!", 0);
    let sync = file.sync_data();
    lower.mark("observed");
    let caller_sync = matches!(fault, Some(Fault::CallerSync { .. }));
    let at_write = fault.is_some() && !writeback && !caller_sync;
    let first = fault.map(|f| match f {
        Fault::Writeback(e) | Fault::Write(e) => e,
        _ => EIO,
    });
    assert_eq!(errno(&write), if at_write { first } else { None });
    assert_eq!(errno(&sync), if at_write { Some(EIO) } else { first });
    assert_eq!(lower.fired(), fault.is_some());
    let probes = probe(&dir, &file);
    lower.mark("probed");
    for (name, result) in &probes {
        match fault {
            None => assert!(result.is_ok(), "{name}: {result:?}"),
            // The kernel can accept a cached write. Its sync must fail.
            Some(_) if writeback && *name == "write" => {}
            Some(_) => assert_eq!(errno(result), Some(EIO), "{name}"),
        }
    }
    drop(file);
    lower.mark("closed");
    let (code, log) = mount.stop();
    lower.mark("unmounted");
    match fault {
        None => assert_eq!((code, log.as_str()), (Some(0), "")),
        Some(f) => {
            assert_eq!(code, Some(1), "{log}");
            assert_phase(&log, phase_message(f));
        }
    }
    // Independent control: the same lower file accepts an identical
    // rewrite and a flush once AstraFS has stopped. It must not change
    // what would survive, or it could heal the state under test.
    let durable = lower.durable();
    {
        let image = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lower.image())
            .unwrap();
        let mut header = vec![0; BLOCK_SIZE];
        image.read_exact_at(&mut header, 0).unwrap();
        image.write_all_at(&header, 0).unwrap();
        image.sync_all().unwrap();
    }
    lower.mark("control");
    assert!(
        lower.durable() == durable,
        "the control changed durable bytes"
    );
    let record = lower.stop();
    let control = record.between("unmounted", "control");
    // The rewrite takes the same path as the injected write: page cache or direct.
    assert!(control.iter().any(|e| e.errno.is_none()
        && e.call
            == Call::Write {
                offset: 0,
                len: BLOCK_SIZE,
                cached: !direct
            }));
    assert!(
        control
            .iter()
            .any(|e| e.errno.is_none() && lower::is_fsync(&e.call))
    );
    let after = record.between("observed", "unmounted");
    let new = record.between("observed", "probed");
    let cleanup = record.between("closed", "unmounted");
    let cleanup_calls = |c: &Call| matches!(c, Call::Flush | Call::Release);
    let summary;
    if let Some(f) = fault {
        let at = check_injection(&record, f);
        // No retry, no new daemon request and no shutdown barrier.
        let end = record.at("unmounted");
        assert_eq!(lower::count(&record.trace[at + 1..end], lower::is_fsync), 0);
        assert_eq!(lower::count(after, lower::is_data), 0, "{after:?}");
        let inflight = record.between("armed", "observed")[at - record.at("armed")..]
            .iter()
            .filter(|e| lower::is_write(&e.call))
            .count();
        summary = format!("inflight_writes={inflight} new_daemon_calls=0");
        let armed = record.armed.as_deref().unwrap();
        let old = view(armed, regions);
        let new = view(
            &apply(armed, regions, |_, fs| {
                client_write(fs, writeback, b"after!")
            }),
            regions,
        );
        assert_eq!(verify(&record, regions, &old, &new), [expected_outcome(f)]);
    } else {
        // The same probes reach the lower filesystem when nothing failed.
        assert!(lower::count(new, lower::is_write) > 0);
        assert!(lower::count(new, lower::is_fsync) > 0);
        assert!(lower::count(cleanup, lower::is_fsync) > 0, "shutdown sync");
        summary = format!(
            "probe_writes={} probe_flushes={}",
            lower::count(new, lower::is_write),
            lower::count(new, lower::is_fsync)
        );
        let armed = record.armed.as_deref().unwrap();
        let old = view(armed, regions);
        let new = view(
            &apply(armed, regions, |_, fs| {
                client_write(fs, writeback, b"after!");
                client_write(fs, writeback, b"again!");
                let created = fs.create(ROOT, b"new", Access::Write).unwrap();
                fs.close(created).unwrap();
                let file = fs.open(ROOT, b"file", Access::Write).unwrap();
                fs.truncate(file, 1).unwrap();
                fs.close(file).unwrap();
            }),
            regions,
        );
        assert_eq!(verify(&record, regions, &old, &new), [Outcome::Installed]);
    }
    assert!(lower::count(cleanup, |c| !cleanup_calls(c) && !lower::is_fsync(c)) == 0);
    println!(
        "LINUX2_LATCH mode={} lower={} fault={fault:?} write={:?} sync={:?} {summary}",
        if writeback {
            "writeback"
        } else {
            "write-through"
        },
        if direct { "direct" } else { "cached" },
        errno(&write),
        errno(&sync),
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Durability {
    Data,
    File,
    Directory,
    Mapping,
}

#[test]
#[ignore = "requires /dev/fuse"]
fn each_durability_call_reports_publication_and_caller_sync_failures() {
    let (seed, regions) = seed(1, 96);
    for call in [
        Durability::Data,
        Durability::File,
        Durability::Directory,
        Durability::Mapping,
    ] {
        for writeback in [false, true] {
            for fault in [
                Fault::Flush {
                    group: 1,
                    barrier: Barrier::Publish,
                    keep: true,
                },
                Fault::CallerSync { group: 1 },
            ] {
                durability_case(&seed, &regions, call, writeback, fault);
            }
        }
    }
}

fn durability_case(
    seed: &[u8],
    regions: &[Region],
    call: Durability,
    writeback: bool,
    fault: Fault,
) {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("mnt");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("file");
    let lower = Lower::start(seed.to_vec(), regions, false);
    let mount = Mounted::start(&lower.image(), &dir, writeback);
    let parent = File::open(&dir).unwrap();
    let rw = || OpenOptions::new().read(true).write(true).open(&path);
    let file = rw().unwrap();
    let dup = file.try_clone().unwrap();
    let other = rw().unwrap();
    let other_dir = File::open(&dir).unwrap();
    lower.arm(Some(fault));
    let sync = |f: &File| match call {
        Durability::Data => f.sync_data(),
        _ => f.sync_all(),
    };
    let (change, first, again) = match call {
        Durability::Data | Durability::File => {
            let change = file.write_all_at(b"after!", 0);
            lower.mark("changed");
            (change, sync(&file), sync(&file))
        }
        Durability::Directory => {
            let change = fs::rename(&path, dir.join("moved"));
            lower.mark("changed");
            (change, parent.sync_all(), parent.sync_all())
        }
        Durability::Mapping => {
            let [first, again] = sparse::store_and_msync(&file, b'M', || lower.mark("changed"));
            (Ok(()), first, again)
        }
    };
    lower.mark("observed");
    // Namespace changes always run synchronously in the daemon.
    let publish = matches!(fault, Fault::Flush { .. });
    let synchronous = matches!(call, Durability::Directory)
        || (!writeback && matches!(call, Durability::Data | Durability::File));
    let change_fails = publish && synchronous;
    assert_eq!(errno(&change), change_fails.then_some(EIO), "{call:?}");
    assert_eq!(errno(&first), Some(EIO), "{call:?}");
    assert!(lower.fired());
    let later = [
        ("again", again),
        ("dup", sync(&dup)),
        ("independent", sync(&other)),
        (
            "directory",
            if call == Durability::Directory {
                other_dir.sync_all()
            } else {
                parent.sync_all()
            },
        ),
    ];
    for (name, result) in &later {
        assert_eq!(errno(result), Some(EIO), "{call:?} {name}");
    }
    lower.mark("repeated");
    drop((file, dup, other, parent, other_dir));
    let (code, log) = mount.stop();
    lower.mark("unmounted");
    assert_eq!(code, Some(1), "{log}");
    assert_phase(&log, phase_message(fault));
    let record = lower.stop();
    let at = check_injection(&record, fault);
    assert_eq!(lower::count(&record.trace[at + 1..], lower::is_fsync), 0);
    assert_eq!(
        lower::count(record.between("observed", "unmounted"), lower::is_data),
        0
    );
    // Locate each layer in the lower trace.
    let armed = record.at("armed");
    let changed = record.at("changed");
    let receipt = record.trace[armed..]
        .iter()
        .position(|e| lower::is_write(&e.call))
        .map(|i| armed + i)
        .unwrap();
    let deferred = receipt > changed;
    assert_eq!(
        deferred, !synchronous,
        "{call:?}: the kernel must hold cached and mapped data until the sync"
    );
    let flushes: Vec<_> = record.trace[armed..]
        .iter()
        .filter(|e| lower::is_fsync(&e.call))
        .collect();
    let stage = |barrier: Barrier| {
        flushes
            .iter()
            .find(|e| flush(e).contains(&(1, barrier)))
            .map_or("none", |e| if e.errno.is_some() { "failed" } else { "ok" })
    };
    let publication = stage(Barrier::Publish);
    let checkpoint = stage(Barrier::Checkpoint);
    assert_eq!(publication, if publish { "failed" } else { "ok" });
    assert_eq!(checkpoint, if publish { "none" } else { "ok" });
    println!(
        "LINUX2_CALL mode={} call={call:?} fault={} accepted={:?} receipt={} publication={publication} checkpoint={checkpoint} durability={:?} later={:?}",
        if writeback {
            "writeback"
        } else {
            "write-through"
        },
        if publish { "publish" } else { "caller-sync" },
        errno(&change),
        if deferred { "at-sync" } else { "before-return" },
        errno(&first),
        later
            .iter()
            .map(|(n, r)| (*n, errno(r)))
            .collect::<Vec<_>>(),
    );
    let armed = record.armed.as_deref().unwrap();
    let old = view(armed, regions);
    let new = view(
        &apply(armed, regions, |_, fs| match call {
            Durability::Data | Durability::File => client_write(fs, writeback, b"after!"),
            Durability::Directory => fs.rename(ROOT, b"file", ROOT, b"moved").unwrap(),
            Durability::Mapping => {
                let mut page = [0; BLOCK_SIZE];
                page[sparse::MARK % BLOCK_SIZE] = b'M';
                let start = sparse::MARK - sparse::MARK % BLOCK_SIZE;
                overwrite(fs, start as u64, &page);
            }
        }),
        regions,
    );
    assert_eq!(
        verify(&record, regions, &old, &new),
        [expected_outcome(fault)]
    );
}

#[test]
#[ignore = "requires /dev/fuse"]
fn failed_shutdown_sync_is_reported_after_every_client_sync_succeeded() {
    let (seed, regions) = seed(1, 96);
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mnt");
        fs::create_dir(&dir).unwrap();
        let lower = Lower::start(seed.clone(), &regions, false);
        let mount = Mounted::start(&lower.image(), &dir, writeback);
        {
            let file = OpenOptions::new()
                .write(true)
                .open(dir.join("file"))
                .unwrap();
            file.write_all_at(b"after!", 0).unwrap();
            file.sync_all().unwrap();
            File::open(&dir).unwrap().sync_all().unwrap();
        }
        lower.arm(Some(Fault::Clean));
        let (code, log) = mount.stop();
        lower.mark("observed");
        assert_eq!(code, Some(1), "{log}");
        // The final barrier is the daemon's own. Its phase stays visible.
        println!("LINUX2_SHUTDOWN mode={writeback} log={log:?}");
        assert!(log.contains("phase: Sync"), "{log}");
        assert!(log.contains("code: 5"), "{log}");
        let record = lower.stop();
        let at = check_injection(&record, Fault::Clean);
        assert_eq!(lower::count(&record.trace[at + 1..], lower::is_data), 0);
        assert_eq!(
            lower::count(record.between("armed", "observed"), lower::is_fsync),
            1
        );
        let armed = record.armed.as_deref().unwrap();
        let old = view(armed, &regions);
        // Durable before the failure. The error must still be reported.
        assert_eq!(old.files[&(1, b"file".to_vec())][..6], *b"after!");
        assert_eq!(verify(&record, &regions, &old, &old), [Outcome::Old]);
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn space_exhaustion_stays_local_but_a_backing_enospc_stops_the_session() {
    let blocks = astrafs_linux::MIN_PAGED_BLOCKS + 8;
    let (seed, regions) = seed(1, blocks);
    for writeback in [false, true] {
        // Ordinary exhaustion: the allocator refuses before any lower I/O.
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mnt");
        fs::create_dir(&dir).unwrap();
        let lower = Lower::start(seed.clone(), &regions, false);
        let mount = Mounted::start(&lower.image(), &dir, writeback);
        let file = OpenOptions::new()
            .write(true)
            .open(dir.join("file"))
            .unwrap();
        let free = nix::sys::statvfs::statvfs(&dir).unwrap().blocks_free();
        assert!(free > 0);
        let fill = File::create_new(dir.join("fill")).unwrap();
        fill.write_all_at(&vec![0x46; free as usize * BLOCK_SIZE], 0)
            .unwrap();
        fill.sync_all().unwrap();
        lower.mark("full");
        let refused = file
            .write_all_at(&[1; BLOCK_SIZE], 4 * BLOCK_SIZE as u64)
            .and_then(|_| file.sync_all());
        lower.mark("refused");
        assert_eq!(errno(&refused), Some(ENOSPC));
        // Truncation frees space at once. An unlinked file would keep its
        // blocks until the kernel forgets its lookup pin.
        fill.set_len(0).unwrap();
        drop(fill);
        file.write_all_at(&[1; BLOCK_SIZE], 4 * BLOCK_SIZE as u64)
            .unwrap();
        file.sync_all().unwrap();
        drop(file);
        mount.finish();
        let record = lower.stop();
        assert_eq!(
            writes_or_flushes(record.between("full", "refused")),
            0,
            "the allocator must refuse before the backing file"
        );
        let after = check(&record.stable, &regions);
        assert!(matches!(
            after[0].inspection.state,
            JournalState::Clean { .. }
        ));
        assert_eq!(after[0].accounting.files, 2);
        assert_eq!(after[0].accounting.allocated_blocks, 2);
        let (files, _) = reopen(&record.stable, &regions);
        let mut expected = b"before".to_vec();
        expected.resize(sparse::LEN, 0);
        expected[4 * BLOCK_SIZE..5 * BLOCK_SIZE].fill(1);
        assert!(files[&(1, b"file".to_vec())] == expected);
        assert!(files[&(1, b"fill".to_vec())].is_empty());
        assert_eq!(files.len(), 2);

        // The same errno from the backing file stops the whole session.
        for (fault, direct) in [
            (Fault::Writeback(ENOSPC), false),
            (Fault::Write(ENOSPC), true),
        ] {
            let tmp = tempdir().unwrap();
            let dir = tmp.path().join("mnt");
            fs::create_dir(&dir).unwrap();
            let lower = Lower::start(seed.clone(), &regions, direct);
            let mount = Mounted::start(&lower.image(), &dir, writeback);
            let file = OpenOptions::new()
                .write(true)
                .open(dir.join("file"))
                .unwrap();
            lower.arm(Some(fault));
            let first = file
                .write_all_at(b"after!", 0)
                .and_then(|_| file.sync_all());
            lower.mark("observed");
            assert_eq!(errno(&first), Some(ENOSPC));
            assert_eq!(errno(&file.sync_all()), Some(EIO));
            assert_eq!(errno(&File::create_new(dir.join("new"))), Some(EIO));
            drop(file);
            let (code, log) = mount.stop();
            lower.mark("unmounted");
            assert_eq!(code, Some(1), "{log}");
            assert_phase(&log, phase_message(fault));
            let record = lower.stop();
            check_injection(&record, fault);
            assert_eq!(
                lower::count(record.between("observed", "unmounted"), lower::is_data),
                0
            );
            let armed = record.armed.as_deref().unwrap();
            let old = view(armed, &regions);
            assert_eq!(verify(&record, &regions, &old, &old), [Outcome::Old]);
        }
    }
}

#[test]
#[ignore = "requires /dev/fuse"]
fn second_root_publication_failure_stops_its_sibling_and_keeps_synced_records() {
    let (seed, regions) = seed(2, 130);
    // The original fixture watches blocks 2 and 3. Group 2 must not.
    assert_eq!((regions[0].checkpoint, regions[0].commit), (2, 3));
    assert_eq!(regions[1].checkpoint, regions[1].blocks.start);
    assert!(regions[1].checkpoint >= regions[0].blocks.end);
    assert_eq!(regions[1].commit, regions[1].checkpoint + 1);
    for writeback in [false, true] {
        for keep in [false, true] {
            group_case(&seed, &regions, writeback, keep);
        }
    }
}

fn group_case(seed: &[u8], regions: &[Region], writeback: bool, keep: bool) {
    let tmp = tempdir().unwrap();
    let one = tmp.path().join("one");
    let two = tmp.path().join("two");
    fs::create_dir(&one).unwrap();
    fs::create_dir(&two).unwrap();
    let lower = Lower::start(seed.to_vec(), regions, false);
    let daemon = Mounted::pair(&lower.image(), &one, &two, writeback);
    {
        let mut record = File::create_new(one.join("record")).unwrap();
        record.write_all(b"synced").unwrap();
        record.sync_all().unwrap();
        File::open(&one).unwrap().sync_all().unwrap();
    }
    let rw = |p: PathBuf| OpenOptions::new().read(true).write(true).open(p).unwrap();
    let sibling = rw(one.join("file"));
    let sibling_dir = File::open(&one).unwrap();
    let file = rw(two.join("file"));
    let fault = Fault::Flush {
        group: 2,
        barrier: Barrier::Publish,
        keep,
    };
    lower.arm(Some(fault));
    let write = file.write_all_at(b"after!", 0);
    let sync = file.sync_all();
    lower.mark("observed");
    assert_eq!(errno(&write), (!writeback).then_some(EIO));
    assert_eq!(errno(&sync), Some(EIO));
    // Later barriers on the shared backing stop before the device.
    assert_eq!(errno(&sibling.sync_all()), Some(EIO));
    assert_eq!(errno(&sibling_dir.sync_all()), Some(EIO));
    let denied = sibling.write_all_at(b"denied", 0);
    if !writeback {
        assert_eq!(errno(&denied), Some(EIO));
    }
    assert_eq!(errno(&sibling.sync_data()), Some(EIO));
    assert_eq!(errno(&File::create_new(one.join("late"))), Some(EIO));
    lower.mark("refused");
    drop((sibling, sibling_dir, file));
    let (code, log) = daemon.stop();
    lower.mark("unmounted");
    assert_eq!(code, Some(1), "{log}");
    assert!(
        log.contains("group 2: Backing I/O failed during Publish. The commit outcome is unknown."),
        "{log}"
    );
    assert!(
        log.contains("group 1: Backing I/O failed during SharedDevice. Another group failed."),
        "{log}"
    );
    let record = lower.stop();
    let at = check_injection(&record, fault);
    assert_eq!(lower::count(&record.trace[at + 1..], lower::is_fsync), 0);
    assert_eq!(
        lower::count(record.between("observed", "unmounted"), lower::is_data),
        0
    );
    let armed = record.armed.as_deref().unwrap();
    let old = view(armed, regions);
    assert_eq!(old.files[&(1, b"record".to_vec())], b"synced");
    let new = view(
        &apply(armed, regions, |id, fs| {
            if id == 2 {
                client_write(fs, writeback, b"after!");
            }
        }),
        regions,
    );
    let outcomes = verify(&record, regions, &old, &new);
    assert_eq!(
        outcomes,
        [
            Outcome::Old,
            if keep { Outcome::Redo } else { Outcome::Old }
        ]
    );
    println!(
        "LINUX2_GROUP mode={} keep={keep} outcomes={outcomes:?}",
        if writeback {
            "writeback"
        } else {
            "write-through"
        }
    );
}
