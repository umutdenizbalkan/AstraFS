// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Create a format 2 image and mount its groups. Both ask for an explicit opt-in,
//! because the format may still change.

use super::{
    disk::Disk,
    engine::{Engine, ReaderMemory},
    failure::{RecoveryCause, RecoveryFailure},
    memory::{GroupMemory, MountLimits, Parts, RecoveryMemory, reserve},
    report,
    server::{Server, work},
};
use crate::{Image, mount::mountpoint};
use astrafs_core::format2::{
    Context,
    alloc::Allocator,
    header::HeaderChoice,
    inode::Timestamp,
    journal::{recover::recover_observed, writer::GroupWriter},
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

/// Mount groups of a format 2 image, each at its own directory, until all of them
/// are unmounted. `None` stands for the only group of a volume.
///
/// First comes everything that can fail without a look at a journal: the options, the
/// header, the directories and the memory of the whole mount. Then the groups recover
/// one after the other in the order of `roots`, each with one scan. The first failure
/// ends the mount with a [`RecoveryFailure`] inside the error. Groups before it have
/// recovered and stay so, and later ones are not read. No request runs before the last
/// group has recovered.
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

    let mut memory = Vec::new();
    let engines = recover(path, &image, &contexts, limits, &mut memory)?;
    serve(engines, &dirs, limits)
}

/// A group that is ready to run.
pub(super) struct Ready<'a> {
    pub engine: Engine<'a>,
    readers: Vec<ReaderMemory>,
    /// Goes right before the session starts.
    room: Vec<u8>,
}

/// Reserve the memory of the mount, then recover its groups. After the reservation this
/// allocates nothing, and what only recovery needs is gone when it returns.
pub(super) fn recover<'m>(
    path: &Path,
    image: &Image,
    contexts: &[Context],
    limits: &MountLimits,
    memory: &'m mut Vec<GroupMemory>,
) -> io::Result<Vec<Ready<'m>>> {
    let failure = |done, cause| RecoveryFailure {
        image: path.into(),
        order: contexts.iter().map(|c| c.group.id()).collect(),
        done,
        cause,
    };
    let mut ready = Vec::new();
    let mut prepare = || {
        // The largest part first.
        let scratch = RecoveryMemory::new(contexts)?;
        reserve(&mut ready, contexts.len(), "the groups")?;
        reserve(memory, contexts.len(), "the groups")?;
        for context in contexts {
            memory.push(GroupMemory::new(context, limits)?);
        }
        Ok(scratch)
    };
    let mut scratch = prepare().map_err(|e| failure(0, RecoveryCause::Memory(e)))?;
    for (done, (context, memory)) in contexts.iter().zip(memory).enumerate() {
        let group = &context.group;
        let Some(parts) = memory.parts.take() else {
            return Err(io::Error::other("the memory of a group is used twice"));
        };
        let Parts {
            cache,
            desk,
            removed,
            readers,
            room,
        } = parts;
        let mut disk = Disk::new(image.share(), cache, group.start()..group.end());
        let storage = &mut scratch.storage(context);
        let recovery = recover_observed(&mut disk, context, storage, |evidence| {
            #[cfg(test)]
            super::shortages::observed(group.id());
            report::print(|out| report::losses(out, context, &evidence));
        })
        .map_err(|e| failure(done, RecoveryCause::Recovery(e)))?;
        if limits.report {
            report::print(|out| report::counts(out, context, &recovery));
        }
        let (storage, held) = memory.writer.split();
        let mut writer = GroupWriter::new(recovery.admission, storage, held);
        let tables = &mut memory.tables;
        let opens = Opens::new(&writer, &mut tables.opens);
        let ledger = Allocator::new(&mut writer, &mut tables.buffers, &mut tables.reserved)
            .ok_or_else(|| io::Error::other("the group has an allocator already"))?;
        ready.push(Ready {
            engine: Engine::new(*context, disk, writer, ledger, opens, desk, removed, limits),
            readers,
            room,
        });
    }
    Ok(ready)
}

fn serve(
    ready: Vec<Ready<'_>>,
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
    let mut sessions = Vec::with_capacity(ready.len());
    for (ready, dir) in ready.into_iter().zip(dirs) {
        let Ready {
            engine,
            readers,
            room,
        } = ready;
        drop(room);
        let (send, receive) = mpsc::sync_channel(0);
        let server = Server::new(send, engine.removed.clone());
        let session = fuser::Session::new(server, dir, &config).map_err(|e| {
            let text = format!(
                "group {}: {e}. All groups have recovered, and none is mounted",
                engine.group
            );
            io::Error::new(e.kind(), text)
        })?;
        sessions.push((engine, readers, session, Mutex::new(receive)));
    }
    let failures = thread::scope(|scope| {
        let roots: Vec<_> = sessions
            .into_iter()
            .map(|(engine, readers, session, jobs)| {
                scope.spawn(move || {
                    run(&engine, readers, session, &jobs, limits)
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
    readers: Vec<ReaderMemory>,
    session: fuser::Session<Server>,
    jobs: &Mutex<mpsc::Receiver<super::server::Job>>,
    limits: &MountLimits,
) -> io::Result<()> {
    let mut panicked = false;
    let served = thread::scope(|scope| {
        let named = |name: &str| thread::Builder::new().name(format!("{name}-{}", engine.group));
        let mut workers = vec![named("keep").spawn_scoped(scope, || engine.keep())?];
        for memory in readers {
            let reader = engine.reader(memory);
            let worker = named("work").spawn_scoped(scope, || work(engine, reader, jobs));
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
