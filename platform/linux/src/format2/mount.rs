// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Create a format 2 image and mount its groups. Both ask for an explicit opt-in,
//! because the format may still change.

use super::{
    disk::Disk,
    engine::Engine,
    memory::{JournalMemory, MountLimits, Tables},
    report,
    server::{Server, work},
};
use crate::{Image, mount::mountpoint};
use astrafs_core::format2::{
    Context,
    alloc::Allocator,
    header::HeaderChoice,
    inode::Timestamp,
    journal::{
        recover::{RecoverError, recover_observed},
        scan::{Refusal, Retention, ScanError, classify},
        writer::GroupWriter,
    },
    layout::Layout,
    mkfs::{self, Integrity, MkfsConfig, MkfsError, OpenError, open_writable},
    opens::Opens,
};
use fuser::MountOption;
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Mutex, mpsc},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

/// What the command line prints before it creates or mounts a volume.
pub const WARNING: &str = "warning: format 2 is experimental and not frozen. Its layout may change, \
     and a later version may not read this image. Do not keep data in it that you need.";

/// A new format 2 image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format2 {
    pub groups: u32,
    /// Journal blocks of each group.
    pub journal: u32,
    /// Data digests and one-flush commits are experiments of their own.
    pub integrity: Integrity,
}

impl Default for Format2 {
    fn default() -> Self {
        Self {
            groups: 1,
            journal: 1024,
            integrity: Integrity::Off,
        }
    }
}

fn invalid(text: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}

/// Create a format 2 image. Never overwrites a path, and leaves none behind if the
/// geometry is refused.
pub fn format(path: &Path, blocks: u64, options: &Format2) -> io::Result<()> {
    let mut random = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let [volume_id, hash_key] = [0, 16].map(|at| {
        let mut part = [0; 16];
        part.copy_from_slice(&random[at..at + 16]);
        part
    });
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let config = MkfsConfig {
        blocks,
        groups: options.groups,
        journal: options.journal,
        volume_id,
        hash_key,
        label: [0; 64],
        integrity: options.integrity,
        time: Timestamp {
            seconds: i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
            nanoseconds: since.subsec_nanos(),
        },
    };
    Layout::new(blocks, options.groups, options.journal)
        .map_err(|e| invalid(format!("no format 2 volume with this geometry: {e}")))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let dir = File::open(parent.unwrap_or(Path::new(".")))?;
    let mut image = Image::create(path, blocks)?;
    mkfs::format(&mut image, &config).map_err(|error| match error {
        MkfsError::Device(error) => error,
        MkfsError::Config(error) => invalid(format!("invalid configuration: {error}")),
        error => io::Error::other(format!("cannot create the volume: {error:?}")),
    })?;
    dir.sync_all()
}

/// Where a mount error leaves the image.
fn advice(path: &Path) -> String {
    format!("Run `astrafs check {}` for a report.", path.display())
}

fn refused(path: &Path, group: u32, error: RecoverError<io::Error>) -> io::Error {
    let nothing = "Nothing was written.";
    let (what, state) = match &error {
        RecoverError::Scan(ScanError::Refused(refusal)) => {
            (format!("recovery refuses: {}", reason(refusal)), nothing)
        }
        RecoverError::Io { .. } | RecoverError::Structure { .. } => (
            format!("recovery failed: {error:?}"),
            "The image may have changed, and the next recovery starts over.",
        ),
        _ => (format!("recovery failed: {error:?}"), nothing),
    };
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("group {group}: {what}. {state} {}", advice(path)),
    )
}

/// The refusal in words, with its evidence.
fn reason(refusal: &Refusal) -> String {
    let text = match refusal {
        Refusal::Unformatted => "the group has no journal tail",
        Refusal::NoValidTail(_) => "no journal tail is valid",
        Refusal::CleanContradiction(_) => "a journal tail contradicts itself",
        Refusal::ContradictoryTails(_) => "the journal tails contradict each other",
        Refusal::TailCopies { .. } => "two copies of a journal tail differ",
        Refusal::Descriptor { .. } => "a transaction in the journal is not valid",
        Refusal::RingOverlap { .. } => "a transaction overlaps an older one",
        Refusal::Hybrid { .. } => "a transaction uses an unsupported feature",
        Refusal::DataBudget { .. } | Refusal::DataCount { .. } => {
            "a transaction disagrees with its data count"
        }
        Refusal::CoveredImage { .. } | Refusal::CoveredGap { .. } => {
            "a transaction that was being installed is damaged or missing"
        }
        Refusal::FollowedImage { .. } => "a transaction before the newest one is damaged",
        Refusal::GapEvidence { .. } => "the journal shows that a transaction is lost",
    };
    format!("{text} ({refusal:?})")
}

/// Mount groups of a format 2 image, each at its own directory, until all of them
/// are unmounted. `None` stands for the only group of a volume.
///
/// Every group is examined before the first one is changed. So a refused recovery
/// writes nothing, whichever group it is.
pub fn mount(path: &Path, roots: &[(Option<u32>, &Path)], limits: &MountLimits) -> io::Result<()> {
    limits.check()?;
    let mut dirs = Vec::with_capacity(roots.len());
    let mut seen = Vec::with_capacity(roots.len());
    for (_, dir) in roots {
        let dir = mountpoint(path, dir)?;
        let meta = dir.metadata()?;
        let key = (meta.dev(), meta.ino());
        if seen.contains(&key) {
            return Err(invalid("duplicate mountpoint".into()));
        }
        seen.push(key);
        dirs.push(dir);
    }

    let mut image = Image::open(path)?;
    if !super::detect(&mut image)? {
        return Err(invalid(
            "this is no format 2 image. Mount it without --experimental-format2".into(),
        ));
    }
    let choice = open_writable(&mut image).map_err(|error| match error {
        OpenError::Device(error) => error,
        error => invalid(format!(
            "cannot open the volume: {error:?}. {}",
            advice(path)
        )),
    })?;
    if matches!(choice, HeaderChoice::Degraded { .. }) {
        eprintln!(
            "astrafs: warning: one header copy is damaged. {}",
            advice(path)
        );
    }
    let decoded = choice.decoded();
    let count = decoded.layout.groups();
    let mut contexts = Vec::with_capacity(roots.len());
    for (id, _) in roots {
        let id = match id {
            Some(id) => *id,
            None if count == 1 => 1,
            None => {
                return Err(invalid(format!(
                    "the volume has {count} groups. Choose one with --group ID, or several with --groups"
                )));
            }
        };
        if contexts.iter().any(|c: &Context| c.group.id() == id) {
            return Err(invalid(format!("group {id} has two directories")));
        }
        let context = Context::new(decoded, id);
        contexts.push(context.ok_or_else(|| invalid(format!("no storage group {id}")))?);
    }

    let mut journals: Vec<_> = contexts
        .iter()
        .map(|context| JournalMemory::new(context, limits))
        .collect();
    let mut tables: Vec<_> = contexts.iter().map(|_| Tables::new(limits)).collect();
    if contexts.len() > 1 {
        for (context, journal) in contexts.iter().zip(&mut journals) {
            classify(
                &mut image,
                context,
                &mut journal.whole(),
                Retention::Release,
            )
            .map_err(|e| refused(path, context.group.id(), RecoverError::Scan(e)))?;
        }
    }
    let mut engines = Vec::with_capacity(contexts.len());
    for ((context, journal), table) in contexts.iter().zip(&mut journals).zip(&mut tables) {
        let group = &context.group;
        let mut disk = Disk::new(
            image.share(),
            limits.cache_bytes,
            group.start()..group.end(),
        );
        let recovery = recover_observed(&mut disk, context, &mut journal.whole(), |evidence| {
            report::print(|out| report::losses(out, context, &evidence));
        })
        .map_err(|e| refused(path, group.id(), e))?;
        if limits.report {
            report::print(|out| report::counts(out, context, &recovery));
        }
        let (storage, held) = journal.writer(limits);
        let mut writer = GroupWriter::new(recovery.admission, storage, held);
        let opens = Opens::new(&writer, &mut table.opens);
        let ledger = Allocator::new(&mut writer, &mut table.buffers, &mut table.reserved)
            .ok_or_else(|| io::Error::other("the group has an allocator already"))?;
        engines.push(Engine::new(*context, disk, writer, ledger, opens, limits));
    }
    serve(&engines, &dirs, limits)
}

fn serve(
    engines: &[Engine<'_>],
    dirs: &[std::path::PathBuf],
    limits: &MountLimits,
) -> io::Result<()> {
    let mut config = fuser::Config::default();
    config.n_threads = Some(1);
    config.mount_options = vec![
        MountOption::FSName("astrafs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::NoAtime,
        MountOption::RW,
    ];
    // All mounts exist before the first request runs. An error here drops those
    // that came before.
    let mut sessions = Vec::with_capacity(engines.len());
    for (engine, dir) in engines.iter().zip(dirs) {
        let (send, receive) = mpsc::sync_channel(0);
        let server = Server::new(send, engine.removed.clone());
        let session = fuser::Session::new(server, dir, &config)
            .map_err(|e| io::Error::new(e.kind(), format!("group {}: {e}", engine.group)))?;
        sessions.push((engine, session, Mutex::new(receive)));
    }
    let failures = thread::scope(|scope| {
        let roots: Vec<_> = sessions
            .into_iter()
            .map(|(engine, session, jobs)| {
                scope.spawn(move || {
                    run(engine, session, &jobs, limits)
                        .map_err(|e| format!("group {}: {e}", engine.group))
                })
            })
            .collect();
        // A group that is unmounted leaves the others usable.
        roots
            .into_iter()
            .filter_map(|root| {
                root.join()
                    .unwrap_or_else(|_| Err("a group's thread panicked".into()))
                    .err()
            })
            .collect::<Vec<_>>()
    });
    if failures.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(failures.join("\n")))
    }
}

/// Serve one group until it is unmounted, then bring everything home.
fn run(
    engine: &Engine<'_>,
    session: fuser::Session<Server>,
    jobs: &Mutex<mpsc::Receiver<super::server::Job>>,
    limits: &MountLimits,
) -> io::Result<()> {
    let mut panicked = false;
    let served = thread::scope(|scope| {
        let named = |name: &str| thread::Builder::new().name(format!("{name}-{}", engine.group));
        let mut workers = vec![named("keep").spawn_scoped(scope, || engine.keep())?];
        for _ in 0..limits.threads {
            let worker = named("work").spawn_scoped(scope, || work(engine, jobs));
            match worker {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    // The session drops here, and with it the last sender.
                    engine.stop();
                    drop(session);
                    return Err(error);
                }
            }
        }
        let served = session.run();
        engine.stop();
        for worker in workers {
            panicked |= worker.join().is_err();
        }
        served
    });
    // Also after an error of the session: the kernel has no more requests.
    let done = engine.checkpoint();
    if limits.report {
        eprintln!("astrafs: group {}: {:?}", engine.group, engine.stats());
    }
    let stopped = "backing I/O failed or metadata is damaged, and later changes were refused. \
                   Inspect a copy with `astrafs check` before the next mount";
    if panicked {
        return Err(io::Error::other("a worker thread panicked"));
    }
    done.map_err(|_| io::Error::other(stopped))?;
    served
}
