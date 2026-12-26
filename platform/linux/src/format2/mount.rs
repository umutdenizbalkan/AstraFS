// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Create a format 2 image and mount its groups. Both ask for an explicit opt-in,
//! because the format may still change.

use super::{
    disk::Disk,
    engine::{Engine, ReaderMemory, lock},
    failure::{RecoveryCause, RecoveryFailure},
    memory::{GroupMemory, MountLimits, Parts, RecoveryMemory, SESSION, reserve},
    report,
    server::{Job, Server, work},
    start::{Gate, Starter, gone, task},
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
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, ScopedJoinHandle},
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
/// recovered and stay so, and later ones are not read. No request and no reclamation runs
/// before the last group has recovered and all of them can start.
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
    /// See [`SESSION`].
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
            handles,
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
            engine: Engine::new(
                *context, disk, writer, ledger, opens, desk, handles, removed, limits,
            ),
            readers,
            room,
        });
    }
    Ok(ready)
}

/// One group on its way from the recovery to its end.
struct Group<'a> {
    engine: Engine<'a>,
    jobs: Mutex<mpsc::Receiver<Job>>,
    /// Set by the first request.
    asked: Arc<AtomicBool>,
    /// Filled when it is mounted, and empty again when it runs.
    place: Mutex<Option<Place>>,
}

/// What a group starts with.
struct Place {
    session: fuser::Session<Server>,
    /// See [`SESSION`].
    room: Vec<u8>,
}

/// Start all groups, or none, and serve them until all are unmounted.
///
/// The order is: every thread of every group, each waiting at the gate; every mount; the
/// gate. Nobody but the caller runs before the gate opens, and after a failure the
/// threads end first and the mounts go last. The one step that comes later is a thread
/// and a buffer that the FUSE library makes for itself in [`fuser::Session::run`], without
/// a sign when it has them. The mount holds the same amount for it until then.
fn serve(ready: Vec<Ready<'_>>, dirs: &[PathBuf], limits: &MountLimits) -> io::Result<()> {
    let mut groups = Vec::with_capacity(ready.len());
    let mut crews = Vec::with_capacity(ready.len());
    let mut rooms = Vec::with_capacity(ready.len());
    for ready in ready {
        let (send, receive) = mpsc::sync_channel(0);
        let asked = Arc::default();
        let server = Server::new(send, ready.engine.removed.clone(), Arc::clone(&asked));
        groups.push(Group {
            engine: ready.engine,
            jobs: Mutex::new(receive),
            asked,
            place: Mutex::new(None),
        });
        crews.push((server, ready.readers));
        rooms.push(ready.room);
    }
    let gate = Gate::new();
    let unmounters = Mutex::new(Vec::with_capacity(groups.len()));
    let (groups, unmounters) = (&groups[..], &unmounters);
    let failures = thread::scope(|scope| {
        let mut starter = Starter::new(scope, &gate);
        let mut servers = Vec::with_capacity(groups.len());
        let mut roots = Vec::with_capacity(groups.len());
        for (group, (server, readers)) in groups.iter().zip(crews) {
            let (engine, id) = (&group.engine, group.engine.group);
            let mut workers = Vec::with_capacity(1 + readers.len());
            workers.push(starter.spawn("keep", id, || engine.keep())?);
            for memory in readers {
                let reader = engine.reader(memory);
                workers.push(starter.spawn("work", id, || work(engine, reader, &group.jobs))?);
            }
            let holder = starter.spawn("hold", id, task)?;
            let root = move || {
                let served = run(group, workers, holder, unmounters, limits);
                served.map_err(|e| format!("group {id}: {e}"))
            };
            roots.push(starter.spawn("root", id, root)?);
            servers.push(server);
        }
        mount_all(groups, servers, dirs, rooms, unmounters)?;
        starter.open();
        // A group that is unmounted leaves the others usable.
        let ends = roots.into_iter().map(ScopedJoinHandle::join);
        let failures = ends.filter_map(|end| match end {
            Ok(end) => end.and_then(Result::err),
            Err(_) => Some("a group's thread panicked".into()),
        });
        Ok(failures.collect::<Vec<_>>())
    });
    let failures = failures.map_err(|e: io::Error| {
        let text = format!("{e}. All groups have recovered, and none is mounted");
        io::Error::new(e.kind(), text)
    })?;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(failures.join("\n")))
    }
}

/// Mount every group. No request is taken yet.
fn mount_all(
    groups: &[Group<'_>],
    servers: Vec<Server>,
    dirs: &[PathBuf],
    mut rooms: Vec<Vec<u8>>,
    unmounters: &Mutex<Vec<fuser::SessionUnmounter>>,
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
    // The library also takes a buffer for the first exchange with the kernel, and gives it
    // back. The last room makes way for it each time and has to come back before the next
    // group, because the allocator may have split what was free.
    let mut room = rooms.pop();
    let mut sessions = Vec::with_capacity(groups.len());
    for ((group, server), dir) in groups.iter().zip(servers).zip(dirs) {
        let id = group.engine.group;
        #[cfg(test)]
        {
            // Without a thread the library refuses to run.
            let runs = super::starts::step("run", id).is_ok();
            config.n_threads = Some(usize::from(runs));
            super::starts::step("mount", id)
                .map_err(|e| io::Error::new(e.kind(), format!("group {id}: {e}")))?;
        }
        drop(room.take());
        let session = fuser::Session::new(server, dir, &config);
        let session = session.map_err(|e| io::Error::new(e.kind(), format!("group {id}: {e}")))?;
        sessions.push(session);
        let mut again = Vec::new();
        reserve(&mut again, SESSION, "a FUSE session").map_err(|e| {
            let text = format!("not enough memory for the mount: {e}");
            io::Error::new(io::ErrorKind::OutOfMemory, text)
        })?;
        room = Some(again);
    }
    rooms.extend(room);
    for ((group, mut session), room) in groups.iter().zip(sessions).zip(rooms) {
        lock(unmounters).push(session.unmount_callable());
        *lock(&group.place) = Some(Place { session, room });
    }
    Ok(())
}

/// Ends the background thread of a group with the one that serves it, also after a panic.
struct Stop<'e, 'a>(&'e Engine<'a>);

impl Drop for Stop<'_, '_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Serve one group until it is unmounted, then bring everything home.
fn run(
    group: &Group<'_>,
    workers: Vec<ScopedJoinHandle<'_, Option<()>>>,
    holder: ScopedJoinHandle<'_, Option<Option<PathBuf>>>,
    unmounters: &Mutex<Vec<fuser::SessionUnmounter>>,
    limits: &MountLimits,
) -> io::Result<()> {
    let engine = &group.engine;
    let stop = Stop(engine);
    let Some(Place { session, room }) = lock(&group.place).take() else {
        return Err(io::Error::other("the group is not mounted"));
    };
    // The library takes their place at once.
    gone(holder.join().ok().flatten().flatten());
    drop(room);
    let mut served = session.run();
    if let Err(error) = &served
        && !group.asked.load(Ordering::Relaxed)
    {
        // It never ran. The mount starts with all groups or not at all.
        let text = format!(
            "the FUSE library did not start: {error}. All groups have recovered, and all are \
             unmounted"
        );
        served = Err(io::Error::new(error.kind(), text));
        for unmounter in &mut *lock(unmounters) {
            if let Err(error) = unmounter.unmount() {
                eprintln!("astrafs: a mount stays until it is unmounted by hand: {error}");
            }
        }
    }
    drop(stop);
    let mut panicked = false;
    for worker in workers {
        panicked |= worker.join().is_err();
    }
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
