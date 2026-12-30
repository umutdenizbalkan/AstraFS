// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Create a format 2 image and mount its groups. Both ask for an explicit opt-in,
//! because the format may still change.

use super::{
    disk::Disk,
    engine::{Engine, ReaderMemory, lock},
    failure::{RecoveryCause, RecoveryFailure},
    memory::{GroupMemory, MountLimits, Parts, RecoveryMemory, SESSION, Shortage, reserve},
    place::{Left, Place, mark},
    report,
    server::{Job, Server, work},
    start::{Ending, Failure, Start, Starter, gone, task},
};
use crate::Image;
use astrafs_core::format2::{
    Context,
    alloc::Allocator,
    header::{CopiesError, Damage, HeaderChoice, VERSION},
    inode::Timestamp,
    journal::{recover::recover_observed, writer::GroupWriter},
    layout::Layout,
    mkfs::{self, Integrity, MkfsConfig, MkfsError, OpenError, open_writable},
    opens::Opens,
};
use fuser::MountOption;
use nix::unistd::{getegid, geteuid};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{Receiver, SyncSender},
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
        // Whoever makes the image has its roots, also if that is not the superuser.
        uid: geteuid().as_raw(),
        gid: getegid().as_raw(),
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

/// An empty directory of the mounting user that does not hold the image.
fn mountpoint(path: &Path, directory: &Path) -> io::Result<PathBuf> {
    let dir = directory.canonicalize()?;
    let meta = dir.metadata()?;
    if !meta.is_dir()
        || meta.uid() != geteuid().as_raw()
        || path.canonicalize()?.starts_with(&dir)
        || fs::read_dir(&dir)?.next().is_some()
    {
        return Err(invalid(
            "use an empty directory owned by the mounting user, separate from the image".into(),
        ));
    }
    fs::metadata("/dev/fuse")
        .map_err(|e| io::Error::new(e.kind(), format!("cannot access /dev/fuse: {e}")))?;
    Ok(dir)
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
/// recovered and stay so, and later ones are not read.
///
/// No request and no reclamation runs before all groups are mounted and each FUSE session
/// has shown that it works. A failure until then ends the mount, and the image stays as the
/// recoveries have left it. After that moment the end of one group, with or without an
/// error, leaves the others alone.
///
/// # What the calling program has to provide
///
/// This is an adapter for Linux and the FUSE library, and an experimental one.
///
/// - **An answer to its own question.** To see that a session works, this runs
///   `/proc/self/exe look-at-mount DIRECTORY` as a child, once for each group, and waits for
///   its end. If applications use the mounts early, the children of all groups can be there at
///   once until the start is over. A program other than `astrafs` has to end such a run
///   with the result of [`look_at`](super::look_at), before it does anything else. Otherwise
///   the start fails or runs that program again.
/// - **Its children.** The program must not ignore `SIGCHLD`, and nothing in it may wait for
///   children that are not its own. Otherwise the end of the child can be lost, and the start
///   then fails with that error.
/// - **`/proc`** of its own process, for the child and the table of mounts.
/// - **Room** for one more task for each group during the start, and for two open files for each
///   group.
///
/// # What is unmounted
///
/// Only the mounts that this has made, known by their source and not by their path. The source is
/// `astrafs-RANDOM-GROUP`, with a new random number for each call, and nothing between this and
/// the kernel may change it. If a mount of somebody else is on top of one or below it, both stay. This then ends the
/// connection of its own if the control files of FUSE are there, and names what is
/// left. Without them it prints the reason and waits until somebody has unmounted it.
///
/// # Errors
///
/// An error before the first request says which group, why, and what is left of the mounts.
/// Afterwards there is one line for each group that has failed. The end of a connection
/// without an unmount is such a failure if its mount is still there, wherever that is, or if the
/// table of mounts cannot be read. If the mount is gone too, nobody can tell that from an
/// unmount. Completed changes are durable in any case.
pub fn mount(path: &Path, roots: &[(Option<u32>, &Path)], limits: &MountLimits) -> io::Result<()> {
    limits.check()?;
    let short = |e| io::Error::from(refusal(path, &[], 0, RecoveryCause::Memory(e)));
    let (mut dirs, mut seen, mut contexts) = (Vec::new(), Vec::new(), Vec::new());
    reserve(&mut dirs, roots.len(), "the directories").map_err(short)?;
    reserve(&mut seen, roots.len(), "the directories").map_err(short)?;
    reserve(&mut contexts, roots.len(), "the groups").map_err(short)?;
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
    let choice = open_writable(&mut image).map_err(|error| match error {
        OpenError::Device(error) => error,
        OpenError::Header(CopiesError::OtherVersion { found }) => invalid(format!(
            "the header has version {found}. This program supports only version {VERSION} and \
             converts no other"
        )),
        OpenError::Header(CopiesError::NoValidCopy([Damage::Blank, Damage::Blank])) => {
            invalid("the image is blank. It has no volume".into())
        }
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
    let mark = mark().map_err(|e| {
        let text = format!("no random number for the mounts: {e}");
        io::Error::new(e.kind(), text)
    })?;
    let launch = Launch::new(contexts.len(), mark);
    let launch = launch.map_err(|e| refusal(path, &contexts, 0, RecoveryCause::Memory(e)))?;
    let groups = recover(path, &image, &contexts, limits, &mut memory)?;
    serve(&groups, &dirs, launch, limits)
}

fn refusal(
    path: &Path,
    contexts: &[Context],
    done: usize,
    cause: RecoveryCause,
) -> RecoveryFailure {
    RecoveryFailure {
        image: path.into(),
        order: contexts.iter().map(|c| c.group.id()).collect(),
        done,
        cause,
    }
}

/// A group from its recovery to its end. It stays in one place, and each thread takes what
/// is its own.
pub(super) struct Ready<'a> {
    pub engine: Engine<'a>,
    readers: Mutex<Vec<ReaderMemory>>,
    /// See [`SESSION`].
    room: Mutex<Vec<u8>>,
    send: Mutex<Option<SyncSender<Job>>>,
    jobs: Mutex<Receiver<Job>>,
    /// Filled when it is mounted, and empty again when it runs.
    session: Mutex<Option<fuser::Session<Server>>>,
    /// Filled when it is about to be mounted.
    place: OnceLock<Arc<Place>>,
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
    let failure = |done, cause| refusal(path, contexts, done, cause);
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
            jobs: (send, jobs),
        } = parts;
        let mut disk = Disk::new(image.share(), cache, *group);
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
            readers: Mutex::new(readers),
            room: Mutex::new(room),
            send: Mutex::new(Some(send)),
            jobs: Mutex::new(jobs),
            session: Mutex::new(None),
            place: OnceLock::new(),
        });
    }
    Ok(ready)
}

/// What the start needs for itself. The mount has it before the first recovery.
struct Launch {
    start: Arc<Start>,
    mounts: Vec<Arc<Place>>,
    config: fuser::Config,
    /// For the sources of the mounts.
    mark: u64,
}

impl Launch {
    fn new(groups: usize, mark: u64) -> Result<Self, Shortage> {
        let mut mounts = Vec::new();
        reserve(&mut mounts, groups, "the start")?;
        let mut config = fuser::Config::default();
        config.n_threads = Some(1);
        config.mount_options = vec![
            MountOption::DefaultPermissions,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::NoExec,
            MountOption::NoAtime,
            MountOption::RW,
        ];
        Ok(Self {
            start: Arc::new(Start::new(groups)?),
            mounts,
            config,
            mark,
        })
    }
}

fn no_memory(shortage: Shortage) -> io::Error {
    let text = format!("not enough memory for the mount: {shortage}");
    io::Error::new(io::ErrorKind::OutOfMemory, text)
}

/// How the thread that serves a group has ended.
enum End {
    /// The start was over before its turn.
    NotRun,
    /// The session ended before the mount was admitted. Nothing has run.
    Early(io::Result<()>),
    Served(io::Result<()>),
}

type Root<'scope> = ScopedJoinHandle<'scope, End>;

/// Why the start has failed.
enum Trouble {
    Error(io::Error),
    /// The end of the start at this group.
    Group(usize, Failure),
}

impl From<io::Error> for Trouble {
    fn from(error: io::Error) -> Self {
        Self::Error(error)
    }
}

/// Start all groups, or none, and serve them until all are unmounted.
///
/// The order is: every thread of every group; every mount; the sessions, one after the
/// other; the admission. See [`super::start`]. The mount holds the memory of a session and
/// the place of its thread until right before the FUSE library asks for them.
fn serve(
    groups: &[Ready<'_>],
    dirs: &[PathBuf],
    launch: Launch,
    limits: &MountLimits,
) -> io::Result<()> {
    let Launch {
        start,
        mounts,
        config,
        mark,
    } = launch;
    let start = &start;
    let served = thread::scope(|scope| {
        let mut starter = Starter::new(scope, start, mounts);
        let mut roots = Vec::new();
        reserve(&mut roots, groups.len(), "the start").map_err(no_memory)?;
        let begun = begin(
            groups,
            dirs,
            start,
            (config, mark),
            limits,
            &mut starter,
            &mut roots,
        );
        // After the admission this does nothing. Otherwise it is the end of every thread
        // and of every mount.
        drop(starter);
        // A group that is unmounted leaves the others usable.
        let ends = roots.into_iter().map(ScopedJoinHandle::join);
        match begun {
            Ok(()) => Ok(failures(groups, ends)),
            Err(Trouble::Error(error)) => Err(error),
            Err(Trouble::Group(at, failure)) => {
                let end = ends.map(Result::ok).nth(at).flatten();
                Err(group_error(&groups[at], &dirs[at], failure, end))
            }
        }
    });
    match served {
        Ok(failures) if failures.is_empty() => Ok(()),
        Ok(failures) => Err(io::Error::other(failures.join("\n"))),
        Err(error) => {
            // The connections of the groups whose turn never came.
            for group in groups {
                drop(lock(&group.session).take());
            }
            let left: String = groups
                .iter()
                .filter_map(|group| group.place.get())
                .map(|place| place.left().advice(place))
                .collect();
            let mut text = format!("{error}. All groups have recovered, and none is mounted");
            if !left.is_empty() {
                text = format!("{error}. All groups have recovered, and none is served.{left}");
            }
            Err(io::Error::new(error.kind(), text))
        }
    }
}

/// The errors of groups that have been served.
fn failures(groups: &[Ready<'_>], ends: impl Iterator<Item = thread::Result<End>>) -> Vec<String> {
    let each = groups.iter().zip(ends).filter_map(|(group, end)| {
        let error = match end {
            Ok(End::Served(result) | End::Early(result)) => result.err()?,
            Ok(End::NotRun) => io::Error::other("the group was not served"),
            Err(_) => io::Error::other("the thread of the group panicked"),
        };
        Some(format!("group {}: {error}", group.engine.group))
    });
    each.collect()
}

/// The error of a start that ended at one group.
fn group_error(group: &Ready<'_>, dir: &Path, failure: Failure, end: Option<End>) -> io::Error {
    let id = group.engine.group;
    match (end, failure) {
        (None, _) => io::Error::other(format!("group {id}: its thread panicked during the start")),
        (_, Failure::Elsewhere) => io::Error::other(format!(
            "group {id}: {} does not lead to the new mount",
            dir.display()
        )),
        (Some(End::Early(Err(e))), _) => {
            let text = format!("group {id}: the FUSE session ended during the start: {e}");
            io::Error::new(e.kind(), text)
        }
        (_, Failure::Unasked(code)) => {
            let error = io::Error::from_raw_os_error(code);
            let text = format!("group {id}: the new mount cannot be looked at: {error}");
            io::Error::new(error.kind(), text)
        }
        (_, Failure::Ended | Failure::Unseen | Failure::Disconnected) => io::Error::other(format!(
            "group {id}: its FUSE connection ended during the start"
        )),
    }
}

/// Everything up to the admission.
fn begin<'scope, 'env, 'a: 'env>(
    groups: &'env [Ready<'a>],
    dirs: &'env [PathBuf],
    start: &'env Arc<Start>,
    config: (fuser::Config, u64),
    limits: &'env MountLimits,
    starter: &mut Starter<'scope, 'env>,
    roots: &mut Vec<Root<'scope>>,
) -> Result<(), Trouble> {
    for (at, (group, dir)) in groups.iter().zip(dirs).enumerate() {
        let (engine, id) = (&group.engine, group.engine.group);
        let mut workers = Vec::new();
        reserve(&mut workers, 1 + limits.threads, "the start").map_err(no_memory)?;
        workers.push(starter.spawn("keep", id, move || {
            if start.turn(at) {
                start.ask(at, dir);
            }
            if start.admitted() {
                engine.keep();
            }
        })?);
        while let Some(memory) = lock(&group.readers).pop() {
            let reader = engine.reader(memory);
            workers.push(starter.spawn("work", id, move || {
                if start.admitted() {
                    work(engine, reader, &group.jobs);
                }
            })?);
        }
        let holder = starter.spawn("hold", id, move || {
            start.turn(at);
            task()
        })?;
        let root = move || {
            if start.turn(at) {
                run(group, at, start, workers, holder, limits)
            } else {
                End::NotRun
            }
        };
        roots.push(starter.spawn("root", id, root)?);
    }
    mount_all(groups, dirs, start, config, &mut starter.mounts)?;
    let places = groups.iter().filter_map(|group| group.place.get());
    let trouble = |(at, failure)| {
        // The question ended without the session. That is a stranger at the path only if the
        // mount of the group is still there. Otherwise its session has ended first.
        let passed = || {
            places
                .clone()
                .nth(at)
                .is_some_and(|place| place.is_passed())
        };
        let failure = match failure {
            Failure::Unseen | Failure::Disconnected if passed() => Failure::Elsewhere,
            Failure::Unseen | Failure::Disconnected => Failure::Ended,
            other => other,
        };
        Trouble::Group(at, failure)
    };
    for at in 0..groups.len() {
        start.run_next(at).map_err(trouble)?;
    }
    #[cfg(test)]
    super::starts::step("admit", 0)?;
    // A session that works does not say that the path leads to it, and that of an earlier
    // group can have changed since its question.
    for (at, place) in places.clone().enumerate() {
        let leads = place.leads().map_err(|e| {
            let text = format!("group {}: the new mount cannot be found: {e}", place.group);
            io::Error::new(e.kind(), text)
        })?;
        if !leads {
            // Without a mount its session is about to end, and only says so later.
            let failure = match place.is_passed() {
                true => Failure::Elsewhere,
                false => Failure::Ended,
            };
            return Err(Trouble::Group(at, failure));
        }
    }
    starter.admit().map_err(trouble)
}

/// Mount every group. No request is taken yet.
fn mount_all(
    groups: &[Ready<'_>],
    dirs: &[PathBuf],
    start: &Arc<Start>,
    (mut config, mark): (fuser::Config, u64),
    mounts: &mut Vec<Arc<Place>>,
) -> io::Result<()> {
    // The library also takes a buffer for the first exchange with the kernel, and gives it
    // back. The last room makes way for it each time and has to come back before the next
    // group, because the allocator may have split what was free.
    let Some(last) = groups.last() else {
        return Ok(());
    };
    for (at, (group, dir)) in groups.iter().zip(dirs).enumerate() {
        let id = group.engine.group;
        let failed = |e: io::Error| io::Error::new(e.kind(), format!("group {id}: {e}"));
        #[cfg(test)]
        {
            // Without a thread the library refuses to run.
            let runs = super::starts::step("run", id).is_ok();
            config.n_threads = Some(usize::from(runs));
            super::starts::step("mount", id).map_err(failed)?;
        }
        let Some(send) = lock(&group.send).take() else {
            return Err(io::Error::other("a group is mounted twice"));
        };
        let removed = Arc::clone(&group.engine.removed);
        let place = Arc::new(Place::new(id, dir, mark).map_err(failed)?);
        let _ = group.place.set(Arc::clone(&place));
        // The only one of its kind in the options, because the library takes the first.
        config
            .mount_options
            .retain(|option| !matches!(option, MountOption::FSName(_)));
        config
            .mount_options
            .push(MountOption::FSName(place.source.clone()));
        let server = Server::new(send, removed, Arc::clone(start), at, Arc::clone(&place));
        drop(std::mem::take(&mut *lock(&last.room)));
        let session = fuser::Session::new(server, dir, &config).map_err(failed)?;
        place.connect(session.as_fd().try_clone_to_owned().map_err(failed)?);
        mounts.push(Arc::clone(&place));
        *lock(&group.session) = Some(session);
        reserve(&mut lock(&last.room), SESSION, "a FUSE session").map_err(no_memory)?;
        #[cfg(test)]
        super::starts::step("look", id).map_err(failed)?;
        place.remember().map_err(failed)?;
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
    group: &Ready<'_>,
    at: usize,
    start: &Start,
    workers: Vec<ScopedJoinHandle<'_, ()>>,
    holder: ScopedJoinHandle<'_, Option<PathBuf>>,
    limits: &MountLimits,
) -> End {
    let engine = &group.engine;
    let ending = Ending(start, at);
    let stop = Stop(engine);
    let (Some(session), Some(place)) = (lock(&group.session).take(), group.place.get()) else {
        return End::Early(Err(io::Error::other("the group is not mounted")));
    };
    // The library takes their place at once.
    gone(holder.join().ok().flatten());
    drop(std::mem::take(&mut *lock(&group.room)));
    #[cfg(test)]
    let served = super::starts::session(start, engine.group, session);
    #[cfg(not(test))]
    let served = session.run();
    let admitted = ending.now();
    drop(stop);
    let mut panicked = false;
    for worker in workers {
        panicked |= worker.join().is_err();
    }
    if !admitted {
        // Nothing has run, so there is nothing to bring home.
        return End::Early(served);
    }
    // Also after an error of the session: the kernel has no more requests.
    let done = engine.checkpoint();
    if limits.report {
        eprintln!("astrafs: group {}: {:?}", engine.group, engine.stats());
    }
    let left = place.left();
    let said = left.advice(place);
    let stopped = "backing I/O failed or metadata is damaged, and later changes were refused. \
                   Inspect a copy with `astrafs check` before the next mount";
    End::Served(if panicked {
        Err(io::Error::other(format!("a worker thread panicked.{said}")))
    } else if done.is_err() {
        Err(io::Error::other(format!("{stopped}.{said}")))
    } else if let Err(e) = served {
        let text =
            format!("the FUSE session failed: {e}. Every completed change is durable.{said}");
        Err(io::Error::new(e.kind(), text))
    } else if matches!(left, Left::Dead(_) | Left::Shared(..)) {
        // An unmount leaves no mount. The library reports both ends in the same way.
        let text = format!(
            "the FUSE connection ended without an unmount. Every completed change is durable.{said}"
        );
        Err(io::Error::other(text))
    } else if left == Left::Unknown {
        let text = format!("the FUSE session ended. Every completed change is durable.{said}");
        Err(io::Error::other(text))
    } else {
        Ok(())
    })
}
