// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! P1 of AFS-METAPERF1: what other requests wait for while the first question for the
//! space counts the bitmap. An experiment, whose results are in `doc/metaperf1.md`. What
//! measures times runs only by hand and with `METAPERF1` set:
//!
//! `METAPERF1=DIR cargo test --release -p astrafs-linux --lib study:: -- --ignored \
//! --nocapture --test-threads=1`
//!
//! DIR has to exist, and may hold other files. Each test works in a new directory
//! `metaperf1-PROCESS-NUMBER` in it, with its own image and mountpoint, and removes only
//! those. The directory stays, and the test says so, if a mount in it may still be live
//! or if it holds anything else. A killed test leaves it too.
//!
//! The engine is the one of a mount. The queue and the workers are copies of those in
//! `server.rs`, which can also schedule a count in other ways. Nothing here is used by a
//! mount, and the size of a portion never reaches another caller of the ledger.

use super::{
    super::{
        memory::MountLimits,
        mount::{Format2, format, mount},
        shortages::mounted,
        tests::one_mount_at_a_time,
    },
    Engine, PAUSE, PlanError, Reader, ReaderMemory, Result, Space, State,
};
use astrafs_core::format2::alloc::SEARCH_BUDGET;
use nix::{
    fcntl::{PosixFadviseAdvice, posix_fadvise},
    sys::statvfs::statvfs,
};
use rustix::time::{ClockId, clock_gettime};
use std::{
    cell::Cell,
    collections::VecDeque,
    env,
    fs::{self, File, OpenOptions},
    io,
    os::unix::{
        ffi::OsStringExt,
        fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{self, Command},
    sync::{
        Barrier, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

const B: usize = 4096;
/// Blocks of the file that the clients read and write.
const FILE: u64 = 1024;
/// What the clients do.
const LOAD: &[&str] = &["read", "write", "new file"];
/// Load before the first question, and the whole length of a run without one.
const LEAD: Duration = Duration::from_millis(60);
const ALONE: Duration = Duration::from_millis(400);

std::thread_local! {
    /// What this thread has waited for the lock of an engine.
    static WAITED: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// From the request for the lock to its arrival.
pub(super) struct Wait(Instant);

impl Wait {
    pub fn begin() -> Self {
        Self(Instant::now())
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        WAITED.set(WAITED.get() + self.0.elapsed());
    }
}

/// How a count that is not at its end goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    /// As in a mount: the worker sleeps, then takes the next portion.
    Keep,
    /// The worker serves one waiting request between two portions. One worker at a time
    /// counts, for all questions.
    Return,
    /// A thread beside the workers counts.
    Own,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    policy: Policy,
    /// Bitmap blocks for each time under the lock.
    portion: u64,
    workers: usize,
    /// Questions at the same time.
    callers: usize,
    /// Whether the count is there before the run.
    counted: bool,
    /// Whether the host has forgotten the pages of the image.
    cold: bool,
    /// One client for each.
    load: &'static [&'static str],
    /// Whether no portion begins before all questions are asked. Not for times.
    held: bool,
}

type Work = Box<dyn FnOnce(&Engine<'_>, &mut Reader) + Send>;

/// A question for the space, which can wait outside of a worker.
struct Question {
    started: Option<Instant>,
    /// Whether the count was still incomplete at its first portion.
    early: bool,
    reply: Sender<Reply>,
}

struct Reply {
    free: Result<u64>,
    started: Instant,
    early: bool,
}

enum Job {
    Work(Work),
    Space(Question),
}

/// One time under the lock.
#[derive(Clone, Copy)]
struct Portion {
    waited: Duration,
    held: Duration,
    /// Processor time in it. The rest of `held` waited for the device.
    processor: Duration,
}

#[derive(Clone, Copy)]
struct Sample {
    kind: &'static str,
    asked: Instant,
    /// Until a worker had it, for the lock, and until the reply. Sums over the requests of
    /// one sample.
    worker: Duration,
    lock: Duration,
    all: Duration,
}

fn processor() -> Duration {
    let now = clock_gettime(ClockId::ThreadCPUTime);
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

impl Engine<'_> {
    /// One step of [`Engine::statfs`], with the limit of this one call. The ledger keeps a
    /// limit, so the usual one is back before the lock is free.
    fn portion(&self, reader: &mut Reader, limit: u64) -> (Portion, Option<Result<Space>>) {
        WAITED.set(Duration::ZERO);
        let mut state = match self.alone() {
            Ok(state) => state,
            Err(code) => panic!("{code}"),
        };
        let (start, used) = (Instant::now(), processor());
        let State {
            disk,
            writer,
            ledger,
            ..
        } = &mut *state;
        ledger.set_budget(limit);
        let counted = ledger.free_blocks(disk, writer);
        ledger.set_budget(SEARCH_BUDGET);
        let answer = match counted {
            Ok(free) => Some(state.space(reader, free)),
            Err(PlanError::Budget { .. }) => None,
            Err(error) => panic!("{error:?}"),
        };
        let done = Portion {
            waited: WAITED.get(),
            held: start.elapsed(),
            processor: processor() - used,
        };
        (done, answer)
    }

    /// The size of the bitmap, and its blocks that the ledger has read to count.
    fn counts(&self) -> (u64, u64, bool) {
        let state = self.shared().unwrap();
        let known = state.ledger.known_free(&state.writer).is_some();
        let blocks = state.context.group.bitmap_blocks();
        (blocks, state.ledger.stats.count_reads, known)
    }
}

/// What the threads of a run share.
struct Shared<'e, 'a> {
    engine: &'e Engine<'a>,
    run: Run,
    jobs: Mutex<Receiver<Job>>,
    /// Questions that no worker has at the moment.
    parked: Mutex<VecDeque<Question>>,
    /// Held by the one worker that counts under [`Policy::Return`].
    counting: Mutex<()>,
    portions: Mutex<Vec<Portion>>,
    own: Sender<Question>,
}

impl Shared<'_, '_> {
    /// One portion for `question`. Gives it back if there is no answer yet.
    fn step(&self, reader: &mut Reader, mut question: Question) -> Option<Question> {
        if question.started.is_none() {
            question.started = Some(Instant::now());
            question.early = !self.engine.counts().2;
        }
        let (portion, answer) = self.engine.portion(reader, self.run.portion);
        self.portions.lock().unwrap().push(portion);
        let Some(answer) = answer else {
            return Some(question);
        };
        let reply = Reply {
            free: answer.map(|space| space.free),
            started: question.started.unwrap(),
            early: question.early,
        };
        question.reply.send(reply).unwrap();
        None
    }

    fn to_the_end(&self, reader: &mut Reader, mut question: Question) {
        while let Some(more) = self.step(reader, question) {
            question = more;
            thread::sleep(PAUSE);
        }
    }

    fn job(&self, reader: &mut Reader, job: Job) {
        match (job, self.run.policy) {
            (Job::Work(work), _) => work(self.engine, reader),
            (Job::Space(question), Policy::Keep) => self.to_the_end(reader, question),
            (Job::Space(question), Policy::Own) => self.own.send(question).unwrap(),
            (Job::Space(question), Policy::Return) => {
                self.parked.lock().unwrap().push_back(question);
                self.count(reader);
            }
        }
    }

    /// Portions for all parked questions with other requests between them.
    fn count(&self, reader: &mut Reader) {
        loop {
            let Ok(one) = self.counting.try_lock() else {
                // The worker that counts finds the question.
                return;
            };
            self.rounds(reader);
            drop(one);
            // One can have come after the last look and before the end of the lock.
            if self.parked.lock().unwrap().is_empty() {
                return;
            }
        }
    }

    fn rounds(&self, reader: &mut Reader) {
        loop {
            let Some(question) = self.parked.lock().unwrap().pop_front() else {
                return;
            };
            let Some(question) = self.step(reader, question) else {
                continue;
            };
            self.parked.lock().unwrap().push_back(question);
            // If another worker has the queue, it is there for the next request.
            let next = self.jobs.try_lock().map(|jobs| jobs.recv_timeout(PAUSE));
            match next {
                Ok(Ok(Job::Work(work))) => work(self.engine, reader),
                Ok(Ok(Job::Space(question))) => self.parked.lock().unwrap().push_back(question),
                Ok(Err(RecvTimeoutError::Timeout)) => {}
                Ok(Err(RecvTimeoutError::Disconnected)) | Err(_) => thread::sleep(PAUSE),
            }
        }
    }

    fn work(&self, mut reader: Reader) {
        loop {
            let job = self.jobs.lock().unwrap().recv();
            match job {
                Ok(job) => self.job(&mut reader, job),
                Err(_) => return,
            }
        }
    }
}

/// One application with one request at a time.
struct Client {
    send: Sender<Job>,
    kind: &'static str,
    samples: Vec<Sample>,
}

impl Client {
    fn request<R: Send + 'static>(
        &self,
        sample: &mut Sample,
        f: impl FnOnce(&Engine<'_>, &mut Reader) -> Result<R> + Send + 'static,
    ) -> R {
        let (tell, answer) = channel();
        let asked = Instant::now();
        let work = move |engine: &Engine<'_>, reader: &mut Reader| {
            let worker = asked.elapsed();
            WAITED.set(Duration::ZERO);
            let result = f(engine, reader).unwrap();
            tell.send((result, worker, WAITED.get())).unwrap();
        };
        self.send.send(Job::Work(Box::new(work))).unwrap();
        let (result, worker, lock) = answer.recv().unwrap();
        sample.worker += worker;
        sample.lock += lock;
        sample.all += asked.elapsed();
        result
    }

    fn sample(&mut self, f: impl FnOnce(&Self, &mut Sample)) {
        let mut sample = Sample {
            kind: self.kind,
            asked: Instant::now(),
            worker: Duration::ZERO,
            lock: Duration::ZERO,
            all: Duration::ZERO,
        };
        f(self, &mut sample);
        self.samples.push(sample);
    }
}

fn place(i: u64) -> u64 {
    i * 389 % FILE * B as u64
}

/// The load: random reads, single durable writes, and new files with all their requests.
fn client(mut c: Client, (inode, fh): (u64, u64), stop: &AtomicBool) -> Vec<Sample> {
    let mut i = 0;
    while !stop.load(Ordering::Relaxed) {
        let kind = c.kind;
        c.sample(|c, s| match kind {
            "read" => {
                let read = c.request(s, move |e, r| {
                    e.read(r, inode, fh, place(i), B).map(<[u8]>::len)
                });
                assert_eq!(read, B);
            }
            "write" => drop(c.request(s, move |e, _| e.write(inode, fh, place(i), &[7; B]))),
            _ => {
                let name = format!("new{i}");
                let (new, fh) = c.request(s, move |e, _| {
                    let (attr, fh) = e.file(1, name.as_bytes())?;
                    Ok((attr.ino.0, fh))
                });
                c.request(s, move |e, _| e.write(new, fh, 0, &[8; B]).map(drop));
                c.request(s, |e, _| e.sync());
                c.request(s, move |e, _| e.release(fh));
            }
        });
        i += 1;
        // Not a benchmark of the throughput.
        thread::sleep(Duration::from_micros(200));
    }
    c.samples
}

struct Outcome {
    samples: Vec<Sample>,
    portions: Vec<Portion>,
    /// From the questions to the first and to the last answer.
    window: (Instant, Instant),
    /// The longest wait of a question for a worker.
    worker: Duration,
    /// Questions that began before the count was complete, and whether the last one had
    /// begun before the first answer.
    early: usize,
    overlap: bool,
    reads: u64,
    /// Each question with the times when it was asked and answered.
    replies: Vec<(Instant, Reply, Instant)>,
}

fn forget(image: &Path) {
    let file = File::open(image).unwrap();
    file.sync_all().unwrap();
    posix_fadvise(&file, 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED).unwrap();
}

fn one(engine: &Engine<'_>, run: Run) -> Outcome {
    let mut reader = engine.reader(ReaderMemory::new().unwrap());
    let file = {
        let attr = engine.lookup(&mut reader, 1, b"file").unwrap().attr;
        (attr.ino.0, engine.open(attr.ino.0).unwrap())
    };
    if run.counted {
        engine.statfs(&mut reader).unwrap();
    }
    let (send, inbox) = channel::<Job>();
    let (queue, jobs): (SyncSender<Job>, _) = sync_channel(0);
    let (own, asked) = channel::<Question>();
    let shared = Shared {
        engine,
        run,
        jobs: Mutex::new(jobs),
        parked: Mutex::default(),
        counting: Mutex::default(),
        portions: Mutex::default(),
        own,
    };
    let before = engine.counts().1;
    let stop = AtomicBool::new(false);
    let mut outcome = thread::scope(|scope| {
        let shared = &shared;
        for _ in 0..run.workers {
            let reader = engine.reader(ReaderMemory::new().unwrap());
            scope.spawn(move || shared.work(reader));
        }
        // The event loop of the server.
        scope.spawn(move || inbox.into_iter().for_each(|job| queue.send(job).unwrap()));
        let (end, ended) = channel::<()>();
        let mut reader = engine.reader(ReaderMemory::new().unwrap());
        scope.spawn(move || {
            while ended.try_recv().is_err() {
                if let Ok(question) = asked.recv_timeout(Duration::from_millis(1)) {
                    shared.to_the_end(&mut reader, question);
                }
            }
        });
        let clients: Vec<_> = run
            .load
            .iter()
            .map(|kind| {
                let samples = Vec::new();
                let client_of = Client {
                    send: send.clone(),
                    kind,
                    samples,
                };
                let stop = &stop;
                scope.spawn(move || client(client_of, file, stop))
            })
            .collect();
        thread::sleep(LEAD);
        let begin = Instant::now();
        let together = Barrier::new(run.callers);
        let all_asked = Barrier::new(run.callers + 1);
        let replies: Vec<_> = thread::scope(|scope| {
            let lock = run.held.then(|| engine.alone().unwrap());
            let callers: Vec<_> = (0..run.callers)
                .map(|_| {
                    let (send, together, all_asked) = (send.clone(), &together, &all_asked);
                    scope.spawn(move || {
                        let (reply, answer) = channel();
                        together.wait();
                        let asked = Instant::now();
                        let question = Question {
                            started: None,
                            early: false,
                            reply,
                        };
                        send.send(Job::Space(question)).unwrap();
                        if run.held {
                            all_asked.wait();
                        }
                        let reply: Reply = answer.recv().unwrap();
                        assert!(*reply.free.as_ref().unwrap() > 0);
                        (asked, reply, Instant::now())
                    })
                })
                .collect();
            if let Some(lock) = lock {
                all_asked.wait();
                drop(lock);
            }
            callers.into_iter().map(|c| c.join().unwrap()).collect()
        });
        if run.callers == 0 {
            thread::sleep(ALONE);
        }
        let finish = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let samples = clients.into_iter().flat_map(|c| c.join().unwrap());
        let samples = samples.collect();
        end.send(()).unwrap();
        drop(send);
        let first = replies.iter().map(|r| r.2).min();
        let last_start = replies.iter().map(|r| r.1.started).max();
        Outcome {
            samples,
            portions: Vec::new(),
            window: (begin, finish),
            worker: replies
                .iter()
                .map(|r| r.1.started - r.0)
                .max()
                .unwrap_or_default(),
            early: replies.iter().filter(|r| r.1.early).count(),
            overlap: last_start < first,
            reads: 0,
            replies,
        }
    });
    outcome.portions = shared.portions.into_inner().unwrap();
    outcome.reads = engine.counts().1 - before;
    engine.release(file.1).unwrap();
    outcome
}

/// Least, median, 95th percentile if there are at least 40, and greatest, in milliseconds.
fn spread(mut all: Vec<Duration>) -> String {
    all.sort_unstable();
    let ms = |d: Duration| format!("{:.3}", d.as_secs_f64() * 1e3);
    let n = all.len();
    if n == 0 {
        return ",,".into();
    }
    let tail = if n >= 40 {
        ms(all[(n * 95).div_ceil(100) - 1])
    } else {
        String::new()
    };
    format!("{},{tail},{}", ms(all[n / 2]), ms(all[n - 1]))
}

/// The files of one test, in a directory of their own.
struct Scratch {
    dir: PathBuf,
    /// Only what this test has created.
    image: Option<PathBuf>,
    root: Option<PathBuf>,
    /// Whether something may be mounted at `root`.
    live: bool,
}

impl Scratch {
    /// Never takes a directory that is there already.
    fn new(parent: &Path) -> io::Result<Self> {
        let parent = parent.canonicalize()?;
        let mut number = 0;
        loop {
            let dir = parent.join(format!("metaperf1-{}-{number}", process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    return Ok(Self {
                        dir,
                        image: None,
                        root: None,
                        live: false,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => number += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// A new sparse image with one file.
    fn image(&mut self, blocks: u64) -> io::Result<PathBuf> {
        let path = self.dir.join("image");
        format(&path, blocks, &Format2::default())?;
        self.image = Some(path.clone());
        mounted(&path, &[1], |ready| {
            let engine = &ready[0].engine;
            let (attr, fh) = engine.file(1, b"file").unwrap();
            for i in 0..FILE / 32 {
                let bytes = [i as u8; 32 * B];
                let at = i * 32 * B as u64;
                engine.write(attr.ino.0, fh, at, &bytes).unwrap();
            }
            engine.release(fh).unwrap();
        })?;
        Ok(path)
    }

    fn root(&mut self) -> io::Result<PathBuf> {
        let path = self.dir.join("root");
        fs::create_dir(&path)?;
        self.root = Some(path.clone());
        Ok(path)
    }

    /// Only by name and only empty directories, so nothing else can go.
    fn remove(&self) -> io::Result<()> {
        if self.live {
            return Err(io::Error::other("a mount in it may still be live"));
        }
        self.root.as_ref().map_or(Ok(()), fs::remove_dir)?;
        self.image.as_ref().map_or(Ok(()), fs::remove_file)?;
        fs::remove_dir(&self.dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!("METAPERF1 leaves {}: {error}", self.dir.display());
        }
    }
}

const BASE: Run = Run {
    policy: Policy::Keep,
    portion: SEARCH_BUDGET,
    workers: 4,
    callers: 4,
    counted: false,
    cold: false,
    load: LOAD,
    held: false,
};

fn settings() -> Option<(PathBuf, u64, usize)> {
    let Some(dir) = env::var_os("METAPERF1") else {
        println!("METAPERF1 names no directory, so nothing is measured");
        return None;
    };
    let number = |name: &str, or| env::var(name).map_or(or, |v| v.parse().unwrap());
    let (gib, trials) = (number("GIB", 1024), number("TRIALS", 3) as usize);
    Some((dir.into(), gib, trials))
}

/// Every policy, size of a portion and number of workers beside three clients.
#[test]
#[ignore = "an experiment that measures times"]
fn first_question() {
    let Some((dir, gib, trials)) = settings() else {
        return;
    };
    let _alone = one_mount_at_a_time();
    let mut work = Scratch::new(&dir).unwrap();
    let image = work.image(gib << 18).unwrap();
    // Apart from the times, and before the clients change the image.
    check_replies(&image, &[64, SEARCH_BUDGET]);
    let mut runs = Vec::new();
    for (workers, callers) in [(1, 1), (4, 1), (4, 4)] {
        for policy in [Policy::Keep, Policy::Return, Policy::Own] {
            for portion in [16, 32, 64, 1024] {
                runs.push(Run {
                    policy,
                    portion,
                    workers,
                    callers,
                    ..BASE
                });
            }
        }
        for portion in [64, 1024] {
            runs.push(Run {
                portion,
                workers,
                callers,
                cold: true,
                ..BASE
            });
        }
        // Without a question, and with a count that is there already.
        for (callers, counted) in [(0, false), (callers, true)] {
            runs.push(Run {
                workers,
                callers,
                counted,
                ..BASE
            });
        }
    }
    println!(
        "COUNT,gib,workers,callers,policy,portion,counted,cold,trial,blocks,reads,portions,\
         total_ms,hold_p50,hold_p95,hold_max,hold_sum,processor_sum,wait_sum,wait_max,\
         question_worker_max,early,overlap"
    );
    println!(
        "BESIDE,gib,workers,callers,policy,portion,counted,cold,kind,n,\
         all_p50,all_p95,all_max,worker_p50,worker_p95,worker_max,lock_p50,lock_p95,lock_max"
    );
    let mut beside: Vec<Vec<Sample>> = vec![Vec::new(); runs.len()];
    for trial in 0..trials {
        for i in 0..runs.len() {
            let at = (i * 7 + trial * 5) % runs.len();
            assert!(!runs.len().is_multiple_of(7));
            let run = runs[at];
            if run.cold {
                forget(&image);
            }
            let (outcome, blocks, free) = mounted(&image, &[1], |ready| {
                let engine = &ready[0].engine;
                // A new file each time would fill the directory.
                let outcome = one(engine, run);
                for i in 0.. {
                    if engine
                        .unlink(1, format!("new{i}").as_bytes(), false)
                        .is_err()
                    {
                        break;
                    }
                }
                let mut reader = engine.reader(ReaderMemory::new().unwrap());
                let free = engine.statfs(&mut reader).unwrap().free;
                (outcome, engine.counts().0, free)
            })
            .unwrap();
            let Outcome {
                portions, window, ..
            } = &outcome;
            let sum = |f: fn(&Portion) -> Duration| portions.iter().map(f).sum::<Duration>();
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            println!(
                "COUNT,{},{trial},{blocks},{},{},{:.3},{},{:.3},{:.3},{:.3},{:.3},{:.3},{},{}",
                label(gib, run),
                outcome.reads,
                portions.len(),
                ms(window.1 - window.0),
                spread(portions.iter().map(|p| p.held).collect()),
                ms(sum(|p| p.held)),
                ms(sum(|p| p.processor)),
                ms(sum(|p| p.waited)),
                ms(portions.iter().map(|p| p.waited).max().unwrap_or_default()),
                ms(outcome.worker),
                outcome.early,
                outcome.overlap,
            );
            if !run.counted && run.callers != 0 {
                // Each home once, except those that a pin replaces or that repeat.
                assert!(outcome.reads <= blocks && outcome.reads + 8 >= blocks);
                if blocks > 10 * run.portion
                    && run.callers == run.workers
                    && run.policy != Policy::Own
                {
                    assert!(outcome.overlap, "{run:?}");
                }
            }
            // A new ledger finds the same number in the committed bitmap.
            if trial == 0 && gib <= 1024 {
                assert_eq!(exact(&image, run), free, "{run:?}");
            }
            let inside = |s: &&Sample| s.asked < window.1 && s.asked + s.all > window.0;
            beside[at].extend(outcome.samples.iter().filter(inside));
        }
    }
    for (run, samples) in runs.iter().zip(&beside) {
        for kind in ["read", "write", "new file"] {
            let of = |f: fn(&Sample) -> Duration| {
                let own = samples.iter().filter(|s| s.kind == kind);
                spread(own.map(f).collect())
            };
            println!(
                "BESIDE,{},{kind},{},{},{},{}",
                label(gib, *run),
                samples.iter().filter(|s| s.kind == kind).count(),
                of(|s| s.all),
                of(|s| s.worker),
                of(|s| s.lock)
            );
        }
    }
}

fn label(gib: u64, run: Run) -> String {
    format!(
        "{gib},{},{},{:?},{},{},{}",
        run.workers, run.callers, run.policy, run.portion, run.counted, run.cold
    )
}

/// The number of a new ledger that has followed no change, by portions of the size of
/// `run`.
fn exact(image: &Path, run: Run) -> u64 {
    mounted(image, &[1], |ready| {
        let engine = &ready[0].engine;
        let mut reader = engine.reader(ReaderMemory::new().unwrap());
        let answer = (0..).find_map(|_| engine.portion(&mut reader, run.portion).1);
        answer.unwrap().unwrap().free
    })
    .unwrap()
}

/// The bitmap homes of the group as the image has them, after a recovery.
fn homes(image: &Path) -> Vec<u8> {
    let (start, blocks) = mounted(image, &[1], |ready| {
        let group = ready[0].engine.shared().unwrap().context.group;
        (group.bitmap_start(), group.bitmap_blocks())
    })
    .unwrap();
    let mut homes = vec![0; blocks as usize * B];
    let file = File::open(image).unwrap();
    file.read_exact_at(&mut homes, start * B as u64).unwrap();
    homes
}

/// The clear bits of these homes, counted without the code of the core.
fn clear(homes: &[u8]) -> u64 {
    let pages = homes.chunks(B);
    pages
        .map(|page| {
            assert!(page.starts_with(b"AFS2BMAP"));
            let body = page[64..4092].iter();
            body.map(|b| u64::from(b.count_zeros())).sum::<u64>()
        })
        .sum()
}

/// Every answer that a question gets, for each schedule, against the bitmap of an image
/// that nobody changes. Not a measurement: no portion begins before all are asked.
fn check_replies(image: &Path, portions: &[u64]) {
    let bitmap = homes(image);
    let right = clear(&bitmap);
    let mut checked = 0;
    for policy in [Policy::Keep, Policy::Return, Policy::Own] {
        for &portion in portions {
            for (workers, callers) in [(1, 1), (1, 4), (4, 4)] {
                let run = Run {
                    policy,
                    portion,
                    workers,
                    callers,
                    load: &["read"],
                    held: true,
                    ..BASE
                };
                let (outcome, blocks, ledger) = mounted(image, &[1], |ready| {
                    let engine = &ready[0].engine;
                    let outcome = one(engine, run);
                    let ledger = engine.shared().unwrap();
                    let free = ledger.ledger.known_free(&ledger.writer);
                    (outcome, ledger.context.group.bitmap_blocks(), free)
                })
                .unwrap();
                // The state after the answers. It says nothing about them.
                assert_eq!(ledger, Some(right), "the ledger after {run:?}");
                assert!(homes(image) == bitmap, "the image after {run:?}");
                assert_eq!(outcome.reads, blocks, "{run:?}");
                assert!(outcome.portions.len() as u64 >= blocks.div_ceil(portion));

                let replies = outcome.replies;
                assert_eq!(replies.len(), callers);
                let last_asked = replies.iter().map(|r| r.0).max();
                let first_answer = replies.iter().map(|r| r.2).min();
                assert!(last_asked < first_answer, "{run:?}");
                for (_, reply, _) in replies {
                    assert_eq!(reply.free, Ok(right), "a reply of {run:?}");
                    checked += 1;
                }
            }
        }
    }
    println!("REPLIES,{},{right},{checked}", bitmap.len() / B);
}

/// Five bitmap blocks, and portions of one and two of them.
#[test]
fn every_reply_is_the_count_of_the_bitmap() {
    let _alone = one_mount_at_a_time();
    let dir = tempdir().unwrap();
    let mut work = Scratch::new(dir.path()).unwrap();
    let image = work.image(150_000).unwrap();
    check_replies(&image, &[1, 2]);
}

/// All files below `dir` with their contents, and all directories and links.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let kind = path.symlink_metadata().unwrap().file_type();
        if kind.is_dir() {
            found.extend(tree(&path));
            found.push((path, Vec::new()));
        } else if kind.is_symlink() {
            let target = path.read_link().unwrap();
            found.push((path, target.into_os_string().into_vec()));
        } else {
            let bytes = fs::read(&path).unwrap();
            found.push((path, bytes));
        }
    }
    found.sort();
    found
}

/// The names of older images and mountpoints, and those that this process would take
/// first, are someone else's.
#[test]
fn files_of_others_stay_as_they_are() {
    const BLOCKS: u64 = 8_192;
    let _alone = one_mount_at_a_time();
    let dir = tempdir().unwrap();
    let parent = dir.path().canonicalize().unwrap();
    let taken = |i: u32| parent.join(format!("metaperf1-{}-{i}", process::id()));
    for name in ["root", "root/sub"] {
        fs::create_dir(parent.join(name)).unwrap();
    }
    for name in [
        "1024g.img",
        "2g.img",
        "0g.img",
        "image",
        "root/new0",
        "root/sub/x",
    ] {
        fs::write(parent.join(name), format!("marker of {name}")).unwrap();
    }
    fs::create_dir(taken(0)).unwrap();
    fs::write(taken(0).join("image"), "marker").unwrap();
    std::os::unix::fs::symlink("nowhere", taken(1)).unwrap();
    fs::write(taken(2), "marker").unwrap();
    let before = tree(&parent);

    // A geometry that is refused.
    let mut refused = Scratch::new(&parent).unwrap();
    assert_eq!(refused.dir, taken(3));
    assert!(refused.image(0).is_err());
    drop(refused);
    assert_eq!(tree(&parent), before);

    // Two tests at the same time share nothing, and the end of one leaves the other.
    let (mut one, mut two) = (
        Scratch::new(&parent).unwrap(),
        Scratch::new(&parent).unwrap(),
    );
    let images = [&mut one, &mut two].map(|work| {
        let root = work.root().unwrap();
        assert!(root.starts_with(&work.dir) && root != parent.join("root"));
        work.image(BLOCKS).unwrap()
    });
    let inode = |path: &PathBuf| path.metadata().unwrap().ino();
    assert_ne!(one.dir, two.dir);
    assert_ne!(inode(&images[0]), inode(&images[1]));
    // An image that is there already is never replaced.
    let kept = fs::read(&images[1]).unwrap();
    assert!(two.image(BLOCKS).is_err());
    mounted(&images[0], &[1], |ready| {
        ready[0].engine.unlink(1, b"file", false).unwrap();
    })
    .unwrap();
    drop(one);
    assert!(fs::read(&images[1]).unwrap() == kept);
    drop(two);
    assert_eq!(tree(&parent), before);

    // What may be live or is not from the test stays where it is, and so does the image.
    for live in [true, false] {
        let mut work = Scratch::new(&parent).unwrap();
        let (image, root) = (work.image(BLOCKS).unwrap(), work.root().unwrap());
        work.live = live;
        if !live {
            fs::write(root.join("other"), "marker").unwrap();
        }
        let all = tree(&work.dir);
        let dir = work.dir.clone();
        drop(work);
        assert!(tree(&dir) == all && image.exists());
    }
}

/// The limit of a portion ends with it. Every later call of the ledger counts as many
/// bitmap blocks as in a mount.
#[test]
#[ignore = "needs a sparse image of 1 TiB"]
fn the_limit_of_a_portion_stays_in_it() {
    let Some((dir, ..)) = settings() else {
        return;
    };
    let _alone = one_mount_at_a_time();
    let mut work = Scratch::new(&dir).unwrap();
    let image = work.image(1024 << 18).unwrap();
    for limit in [16, 32, 64, 1024] {
        mounted(&image, &[1], |ready| {
            let engine = &ready[0].engine;
            let mut reader = engine.reader(ReaderMemory::new().unwrap());
            for portion in 1..4 {
                assert!(engine.portion(&mut reader, limit).1.is_none());
                assert_eq!(engine.counts().1, limit * portion);
            }
            let State {
                disk,
                writer,
                ledger,
                ..
            } = &mut *engine.alone().unwrap();
            let from = ledger.stats.count_reads;
            let ended = ledger.free_blocks(disk, writer);
            assert!(matches!(ended, Err(PlanError::Budget { .. })));
            assert_eq!(ledger.stats.count_reads - from, SEARCH_BUDGET);
        })
        .unwrap();
    }
}

/// The same question on a real mount with the code of the server as it is. Only times
/// that an application sees.
#[test]
#[ignore = "an experiment that measures times and requires FUSE"]
fn first_question_of_a_mount() {
    let Some((dir, gib, trials)) = settings() else {
        return;
    };
    let _alone = one_mount_at_a_time();
    let mut work = Scratch::new(&dir).unwrap();
    let image = work.image(gib << 18).unwrap();
    let root = work.root().unwrap();
    println!("MOUNT,gib,threads,callers,counted,kind,n,p50,p95,max");
    for (threads, callers, counted) in [
        (1, 1, false),
        (4, 1, false),
        (4, 4, false),
        (4, 4, true),
        (4, 0, false),
    ] {
        let mut all: Vec<(&str, Duration)> = Vec::new();
        for _ in 0..trials {
            let before = root.metadata().unwrap().dev();
            let (path, at) = (image.clone(), root.clone());
            work.live = true;
            let server = thread::spawn(move || {
                let limits = MountLimits {
                    threads,
                    ..MountLimits::default()
                };
                mount(&path, &[(None, &at)], &limits)
            });
            while root.metadata().unwrap().dev() == before {
                assert!(!server.is_finished());
                thread::sleep(Duration::from_millis(2));
            }
            if counted {
                statvfs(&root).unwrap();
            }
            all.extend(applications(&root, callers));
            for i in 0.. {
                if fs::remove_file(root.join(format!("new{i}"))).is_err() {
                    break;
                }
            }
            let ended = Command::new("fusermount3").arg("-u").arg(&root).status();
            assert!(ended.unwrap().success());
            server.join().unwrap().unwrap();
            assert_eq!(root.metadata().unwrap().dev(), before);
            work.live = false;
        }
        for kind in ["statfs", "read", "write", "new file"] {
            let own = all.iter().filter(|s| s.0 == kind).map(|s| s.1);
            let own: Vec<_> = own.collect();
            println!(
                "MOUNT,{gib},{threads},{callers},{counted},{kind},{},{}",
                own.len(),
                spread(own)
            );
        }
    }
}

fn applications(root: &Path, callers: usize) -> Vec<(&'static str, Duration)> {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let clients: Vec<_> = ["read", "write", "new file"]
            .into_iter()
            .map(|kind| {
                let stop = &stop;
                scope.spawn(move || {
                    let mut options = OpenOptions::new();
                    let options = options.read(true).write(true);
                    // Around the page cache, so that each one is a request.
                    let options = options.custom_flags(nix::libc::O_DIRECT);
                    let file = options.open(root.join("file")).unwrap();
                    let mut page = vec![0; 2 * B];
                    let shift = page.as_ptr().align_offset(B);
                    let page = &mut page[shift..shift + B];
                    let mut found = Vec::new();
                    for i in 0.. {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let begin = Instant::now();
                        match kind {
                            "read" => file.read_exact_at(page, place(i)).unwrap(),
                            "write" => file.write_all_at(page, place(i)).unwrap(),
                            _ => {
                                let new = File::create_new(root.join(format!("new{i}"))).unwrap();
                                new.write_all_at(&[8; B], 0).unwrap();
                                new.sync_all().unwrap();
                            }
                        }
                        found.push((kind, begin, Instant::now()));
                        thread::sleep(Duration::from_micros(200));
                    }
                    found
                })
            })
            .collect();
        thread::sleep(LEAD);
        let begin = Instant::now();
        let questions: Vec<_> = (0..callers)
            .map(|_| {
                scope.spawn(|| {
                    let asked = Instant::now();
                    statvfs(root).unwrap();
                    asked.elapsed()
                })
            })
            .collect();
        let questions: Vec<_> = questions.into_iter().map(|q| q.join().unwrap()).collect();
        if callers == 0 {
            thread::sleep(ALONE);
        }
        let end = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let samples = clients.into_iter().flat_map(|c| c.join().unwrap());
        let inside = samples.filter(|s| s.1 < end && s.2 > begin);
        let mut all: Vec<_> = inside.map(|s| (s.0, s.2 - s.1)).collect();
        all.extend(questions.into_iter().map(|q| ("statfs", q)));
        all
    })
}
