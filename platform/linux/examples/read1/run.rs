// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One trial of the READ1 matrix. Setup, conditioning, verification and
//! teardown stay outside the timed region of each pass.
use crate::{
    cache,
    layout::{self, Layout, error},
    plan::shuffle,
    probe::{self, Fs, Probe},
    rows::{self, Facts, Row},
};
use astrafs_core::{BLOCK_SIZE as B, Block, InodeId, fs::Access, fs::Handle};
use astrafs_linux::{CacheMode, GroupVolume, Image, Workspace};
use nix::fcntl::{PosixFadviseAdvice, posix_fadvise};
use rustix::time::{ClockId, clock_gettime};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    sync::Barrier,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub struct Scale {
    pub reads: usize,
}

impl Scale {
    pub const FULL: Self = Self { reads: 1024 };
    pub const SMOKE: Self = Self { reads: 256 };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    pub layout: Layout,
    /// Roots receiving reads. Grouped images always mount both roots.
    pub active: u32,
    pub fuse: bool,
    pub hot: bool,
    pub clients: usize,
}

impl Case {
    pub fn path(&self) -> &'static str {
        if self.fuse { "fuse" } else { "api" }
    }

    pub fn backing(&self) -> &'static str {
        if self.hot { "resident" } else { "evicted" }
    }

    pub fn key(&self) -> String {
        format!(
            "{}/{}/{}/{}/{}",
            self.layout.name(),
            self.active,
            self.path(),
            self.backing(),
            self.clients
        )
    }

    /// Clients alternate between active roots. Legacy volumes use root 0.
    fn root(&self, client: usize) -> u32 {
        match self.layout.roots() {
            [only] => *only,
            roots => roots[client % self.active as usize],
        }
    }
}

/// 36 legacy and 16 grouped cases. Eight clients exceed the four
/// workers of one root. Grouped cases match total clients and reads.
pub fn matrix() -> Vec<Case> {
    let mut cases = Vec::new();
    for layout in Layout::ALL {
        let shapes: &[(u32, usize)] = if layout == Layout::Group2 {
            &[(1, 4), (2, 4), (1, 8), (2, 8)]
        } else {
            &[(1, 1), (1, 4), (1, 8)]
        };
        for &(active, clients) in shapes {
            for fuse in [false, true] {
                for hot in [false, true] {
                    cases.push(Case {
                        layout,
                        active,
                        fuse,
                        hot,
                        clients,
                    });
                }
            }
        }
    }
    cases
}

fn ns(start: Instant) -> u64 {
    start.elapsed().as_nanos() as u64
}

/// Process CPU time, including every client thread and the FUSE daemon.
fn cpu() -> u64 {
    let t = clock_gettime(ClockId::ProcessCPUTime);
    (t.tv_sec as u64) * 1_000_000_000 + t.tv_nsec as u64
}

trait Reader: Sync {
    fn read(
        &self,
        client: usize,
        at: u64,
        out: &mut [u8],
        scratch: &mut Block,
    ) -> io::Result<usize>;
}

/// One descriptor per client on its root. A single positional read per
/// request so that a short transfer is detected, never retried.
struct Mounted(Vec<File>);

impl Reader for Mounted {
    fn read(&self, client: usize, at: u64, out: &mut [u8], _: &mut Block) -> io::Result<usize> {
        self.0[client].read_at(out, at)
    }
}

struct Direct<'f, 'd, 'a> {
    roots: &'f [Fs<'d, 'a>],
    handles: Vec<(usize, Handle<'a>)>,
}

impl Reader for Direct<'_, '_, '_> {
    fn read(&self, client: usize, at: u64, out: &mut [u8], s: &mut Block) -> io::Result<usize> {
        let (root, h) = self.handles[client];
        probe::read(&self.roots[root], h, at, out, s).map_err(error)
    }
}

struct Pass {
    elapsed: u64,
    cpu: u64,
    probe: Option<Probe>,
    /// Per client: own elapsed time and every request latency.
    clients: Vec<(u64, Vec<u64>)>,
    after: u64,
}

struct Work<'p> {
    plans: Vec<&'p [usize]>,
    expected: Vec<&'p [u8]>,
    image: &'p Path,
}

// All clients start together. Counters are reset and sampled only while
// no request is outstanding, across all clients and roots.
fn pass(reader: &impl Reader, work: &Work<'_>) -> io::Result<Pass> {
    let n = work.plans.len();
    let mut out: Vec<Vec<u8>> = work.plans.iter().map(|p| vec![0xa5; p.len() * B]).collect();
    let mut lens: Vec<Vec<usize>> = work.plans.iter().map(|p| vec![0; p.len()]).collect();
    let mut times: Vec<Vec<u64>> = work.plans.iter().map(|p| vec![0; p.len()]).collect();
    let (ready, go) = (Barrier::new(n + 1), Barrier::new(n + 1));
    let (elapsed, cpu, probe, spans) = thread::scope(|s| {
        let mut jobs = Vec::with_capacity(n);
        let lanes = out
            .iter_mut()
            .zip(&mut lens)
            .zip(&mut times)
            .zip(&work.plans);
        for (client, (((out, lens), times), plan)) in lanes.enumerate() {
            let (ready, go) = (&ready, &go);
            jobs.push(s.spawn(move || -> io::Result<u64> {
                let mut scratch = [0; B];
                ready.wait();
                go.wait();
                let begin = Instant::now();
                let slots = out
                    .as_chunks_mut::<B>()
                    .0
                    .iter_mut()
                    .zip(lens)
                    .zip(times.iter_mut());
                for (((slot, len), time), &at) in slots.zip(plan.iter()) {
                    let start = Instant::now();
                    *len = reader.read(client, at as u64, slot, &mut scratch)?;
                    *time = ns(start);
                }
                Ok(ns(begin))
            }));
        }
        ready.wait();
        probe::reset();
        let (cpu0, wall) = (cpu(), Instant::now());
        go.wait();
        let spans: Vec<_> = jobs
            .into_iter()
            .map(|j| {
                j.join()
                    .unwrap_or_else(|_| Err(io::Error::other("client panicked")))
            })
            .collect();
        let (elapsed, cpu) = (ns(wall), cpu() - cpu0);
        (elapsed, cpu, probe::sample(), spans)
    });
    let mut clients = Vec::with_capacity(n);
    for (c, span) in spans.into_iter().enumerate() {
        let span = span?;
        let chunks = out[c].as_chunks::<B>().0;
        for ((got, len), &at) in chunks.iter().zip(&lens[c]).zip(work.plans[c]) {
            if *len != B || got != &work.expected[c][at..at + B] {
                return Err(io::Error::other(format!(
                    "client {c} read wrong data at {at}"
                )));
            }
        }
        clients.push((span, std::mem::take(&mut times[c])));
    }
    let after = cache::resident(work.image)?;
    Ok(Pass {
        elapsed,
        cpu,
        probe,
        clients,
        after,
    })
}

fn passes(reader: &impl Reader, work: &Work<'_>, hot: bool) -> io::Result<[Pass; 2]> {
    let first = pass(reader, work)?;
    let repeat = pass(reader, work)?;
    let size = work.image.metadata()?.len();
    if hot && (first.after != size || repeat.after != size) {
        return Err(io::Error::other("backing residency was lost during timing"));
    }
    Ok([first, repeat])
}

fn opened(image: &Path, hot: bool) -> io::Result<u64> {
    let bytes = cache::resident(image)?;
    if hot && bytes != image.metadata()?.len() {
        return Err(io::Error::other("backing residency was lost while opening"));
    }
    Ok(bytes)
}

fn direct(case: Case, work: &Work<'_>) -> io::Result<(u64, [Pass; 2])> {
    let measure = |roots: &mut [Fs<'_, '_>]| -> io::Result<(u64, [Pass; 2])> {
        let mut handles = Vec::new();
        for c in 0..case.clients {
            let index = (case.root(c) as usize).saturating_sub(1);
            let h = roots[index]
                .open(InodeId::ROOT, b"stream", Access::Read)
                .map_err(error)?;
            handles.push((index, h));
        }
        let opened = opened(work.image, case.hot)?;
        let reader = Direct {
            roots: &*roots,
            handles,
        };
        let result = passes(&reader, work, case.hot);
        let Direct { handles, .. } = reader;
        for (index, h) in handles {
            roots[index].close(h).map_err(error)?;
        }
        Ok((opened, result?))
    };
    if case.layout == Layout::Group2 {
        let volume = GroupVolume::open(work.image)?;
        let mut writers = volume.try_claim(&[1, 2])?;
        let mut banks = [Workspace::default(), Workspace::default()];
        let mut roots = Vec::new();
        for (writer, bank) in writers.iter_mut().zip(&mut banks) {
            roots.push(writer.reopen(bank).map_err(error)?);
        }
        measure(&mut roots)
    } else {
        let mut image = Image::open(work.image)?;
        let mut bank = Workspace::default();
        measure(&mut [bank.reopen(&mut image).map_err(error)?])
    }
}

const PATIENCE: Duration = Duration::from_secs(30);

fn mounted_now(points: &[PathBuf], devices: &[u64]) -> io::Result<Vec<bool>> {
    points
        .iter()
        .zip(devices)
        .map(|(p, &d)| Ok(p.metadata()?.dev() != d))
        .collect()
}

// Retry while a just-closed descriptor still holds the mount busy.
fn unmount(points: &[PathBuf], devices: &[u64]) -> io::Result<()> {
    let start = Instant::now();
    loop {
        let live: Vec<_> = points
            .iter()
            .zip(mounted_now(points, devices)?)
            .filter_map(|(p, m)| m.then_some(p))
            .collect();
        if live.is_empty() {
            return Ok(());
        }
        for p in live {
            Command::new("fusermount3").arg("-u").arg(p).status()?;
        }
        if start.elapsed() > PATIENCE {
            return Err(io::Error::other("unmount failed"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// A fresh write-through daemon in this process. Always attempt unmount
/// and join, also after a failed start or a failed measurement.
fn serve<T>(
    image: &Path,
    points: &[PathBuf],
    work: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let devices: Vec<_> = points
        .iter()
        .map(|p| Ok(p.metadata()?.dev()))
        .collect::<io::Result<_>>()?;
    let (path, dirs) = (image.to_owned(), points.to_vec());
    let server = thread::Builder::new()
        .name("read1-daemon".into())
        .spawn(move || match dirs.as_slice() {
            [dir] => astrafs_linux::mount(&path, dir, CacheMode::WriteThrough),
            dirs => {
                let roots: Vec<_> = (1u32..).zip(dirs.iter().map(PathBuf::as_path)).collect();
                astrafs_linux::mount_groups(&path, &roots, CacheMode::WriteThrough)
            }
        })?;
    let start = Instant::now();
    let ready = loop {
        match mounted_now(points, &devices) {
            Ok(m) if m.iter().all(|&m| m) => break Ok(()),
            Err(e) => break Err(e),
            Ok(_) if server.is_finished() => break Err(io::Error::other("daemon exited early")),
            Ok(_) if start.elapsed() > PATIENCE => break Err(io::Error::other("mount timed out")),
            Ok(_) => thread::sleep(Duration::from_millis(5)),
        }
    };
    let result = ready.and_then(|()| work());
    let unmounted = unmount(points, &devices);
    let start = Instant::now();
    while !server.is_finished() && start.elapsed() < PATIENCE {
        thread::sleep(Duration::from_millis(5));
    }
    let joined = if server.is_finished() {
        server
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("daemon panicked")))
    } else {
        Err(io::Error::other("daemon did not exit"))
    };
    let value = result?;
    unmounted?;
    joined?;
    Ok(value)
}

fn fuse(case: Case, work: &Work<'_>, points: &[PathBuf]) -> io::Result<(u64, [Pass; 2])> {
    serve(work.image, points, || {
        let mut files = Vec::new();
        for c in 0..case.clients {
            let root = case.root(c).max(1) as usize;
            let file = File::open(points[root - 1].join("stream"))?;
            // No mounted readahead: each request below reaches the daemon
            // unless the kernel already caches that page.
            posix_fadvise(&file, 0, 0, PosixFadviseAdvice::POSIX_FADV_RANDOM)?;
            files.push(file);
        }
        let opened = opened(work.image, case.hot)?;
        let reader = Mounted(files);
        Ok((opened, passes(&reader, work, case.hot)?))
    })
}

fn sum(facts: &[layout::Facts], f: impl Fn(&layout::Facts) -> u64) -> u64 {
    facts.iter().map(f).sum()
}

fn run_case(base: &Path, trial: u32, seq: usize, scale: Scale, case: Case) -> io::Result<Vec<Row>> {
    let mut temp = tempfile::Builder::new()
        .prefix("astrafs-read1-")
        .tempdir_in(base.canonicalize()?)?;
    let image = temp.path().join("volume");
    let facts = layout::prepare(&image, case.layout)?;
    let digest = layout::digest(&image)?;
    let blocks = case.layout.stream_bytes() / B;
    let plan = shuffle(trial, blocks);
    let per = scale.reads / case.clients;
    let streams: Vec<_> = case
        .layout
        .roots()
        .iter()
        .map(|&r| case.layout.expected(r))
        .collect();
    let work = Work {
        plans: plan[..scale.reads].chunks_exact(per).collect(),
        expected: (0..case.clients)
            .map(|c| streams[(case.root(c) as usize).saturating_sub(1)].as_slice())
            .collect(),
        image: &image,
    };
    let prepared = cache::condition(&image, case.hot)?;
    let (opened, measured) = if case.fuse {
        let mut points = Vec::new();
        for &root in case.layout.roots() {
            let point = temp.path().join(format!("root{root}"));
            fs::create_dir(&point)?;
            points.push(point);
        }
        // Never recursively clean through a potentially live mount.
        temp.disable_cleanup(true);
        let out = fuse(case, &work, &points)
            .inspect_err(|_| eprintln!("retained {}", temp.path().display()))?;
        temp.disable_cleanup(false);
        out
    } else {
        direct(case, &work)?
    };
    // Teardown is complete: check every root, the layout and every byte.
    if layout::verify(&image, case.layout)? != facts || layout::digest(&image)? != digest {
        return Err(io::Error::other("image changed during a read-only case"));
    }
    layout::reopen_and_compare(&image, case.layout)?;
    let image_bytes = image.metadata()?.len();
    temp.close()?;

    let mut rows = Vec::new();
    for (name, pass) in ["first", "repeat"].into_iter().zip(measured) {
        if let Some(p) = pass.probe {
            p.validate(case.fuse, name == "first", scale.reads as u64)
                .map_err(io::Error::other)?;
        }
        let facts = Facts {
            image_bytes,
            prepared,
            opened,
            after: pass.after,
            extents: sum(&facts, |f| f.extents),
            runs: sum(&facts, |f| f.physical_runs),
            catalog_bytes: facts.iter().map(|f| f.catalog_bytes).max().unwrap_or(0),
            inodes: sum(&facts, |f| f.inodes),
        };
        let row = |scope: String, root: String, reads, elapsed, cpu, mut t: Vec<u64>, probe| Row {
            trial,
            seq,
            case,
            pass: name,
            scope,
            root,
            reads,
            elapsed,
            cpu,
            latency: rows::quantiles(&mut t),
            facts,
            probe,
        };
        let roots: Vec<_> = (0..case.clients).map(|c| case.root(c)).collect();
        let mut active: Vec<_> = roots.clone();
        active.sort_unstable();
        active.dedup();
        let all: Vec<u64> = pass.clients.iter().flat_map(|c| c.1.clone()).collect();
        let label = active
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join("+");
        rows.push(row(
            "all".into(),
            label,
            scale.reads as u64,
            pass.elapsed,
            Some(pass.cpu),
            all,
            pass.probe,
        ));
        if active.len() > 1 {
            for &r in &active {
                let mine: Vec<_> = pass
                    .clients
                    .iter()
                    .zip(&roots)
                    .filter(|(_, x)| **x == r)
                    .collect();
                let span = mine.iter().map(|(c, _)| c.0).max().unwrap();
                let times = mine.iter().flat_map(|(c, _)| c.1.clone()).collect();
                rows.push(row(
                    format!("root{r}"),
                    r.to_string(),
                    (per * mine.len()) as u64,
                    span,
                    None,
                    times,
                    None,
                ));
            }
        }
        for (c, (span, times)) in pass.clients.into_iter().enumerate() {
            rows.push(row(
                format!("c{c}"),
                roots[c].to_string(),
                per as u64,
                span,
                None,
                times,
                None,
            ));
        }
    }
    Ok(rows)
}

/// Every case of the matrix once, rotated by trial. The two builds use
/// the same seed and order for a given trial number.
pub fn trial(base: &Path, trial: u32, scale: Scale) -> io::Result<()> {
    let mut cases = matrix();
    let len = cases.len();
    cases.rotate_left(((trial as usize - 1) * 5) % len);
    let mut out = vec![rows::header()];
    for (seq, case) in cases.into_iter().enumerate() {
        let rows = run_case(base, trial, seq, scale, case)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", case.key())))?;
        out.extend(rows.iter().map(Row::csv));
    }
    println!("{}", out.join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_matches_clients_work_and_roots_across_groups() {
        let cases = matrix();
        assert_eq!(cases.len(), 52);
        for case in &cases {
            for scale in [Scale::FULL, Scale::SMOKE] {
                assert_eq!(scale.reads % case.clients, 0);
            }
            let roots: Vec<_> = (0..case.clients).map(|c| case.root(c)).collect();
            if case.layout == Layout::Group2 {
                // Equal clients on each active root and the same total.
                for r in 1..=case.active {
                    let n = roots.iter().filter(|&&x| x == r).count();
                    assert_eq!(n, case.clients / case.active as usize);
                }
            } else {
                assert!(roots.iter().all(|&r| r == 0));
            }
        }
        // The 8-client cases saturate one root's four workers.
        assert!(
            cases
                .iter()
                .any(|c| c.clients == 8 && c.active == 1 && c.fuse)
        );
    }

    // The direct path needs no FUSE: one complete grouped case with both
    // roots active, then the same checks as a full run.
    #[test]
    fn direct_cases_validate_bytes_and_accounting() {
        let _counters = crate::probe::EXCLUSIVE.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for case in matrix()
            .into_iter()
            .filter(|c| !c.fuse && c.clients == 4 && c.hot)
        {
            if !matches!(case.layout, Layout::Dense4 | Layout::Group2) {
                continue;
            }
            let rows = run_case(dir.path(), 3, 0, Scale::SMOKE, case).unwrap();
            let roots = if case.active > 1 {
                case.active as usize
            } else {
                0
            };
            assert_eq!(rows.len(), 2 * (1 + roots + case.clients));
            for row in &rows {
                assert_eq!(
                    row.csv().split(',').count(),
                    rows::header().split(',').count()
                );
                assert!(row.latency.is_sorted());
            }
            assert_eq!(rows[0].probe.is_some(), cfg!(feature = "perf-counters"));
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    fn roots(dir: &Path, layout: Layout) -> Vec<PathBuf> {
        let points: Vec<_> = (1..=layout.roots().len())
            .map(|r| dir.join(format!("{}-{r}", layout.name())))
            .collect();
        points.iter().for_each(|p| fs::create_dir(p).unwrap());
        points
    }

    // The harness must never leave a live mount or a running daemon behind.
    #[test]
    #[ignore = "requires /dev/fuse"]
    fn failed_work_and_failed_start_still_unmount_and_join() {
        let _counters = crate::probe::EXCLUSIVE.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let device = dir.path().metadata().unwrap().dev();
        for layout in [Layout::Dense4, Layout::Group2] {
            let image = dir.path().join(layout.name());
            let facts = layout::prepare(&image, layout).unwrap();
            let digest = layout::digest(&image).unwrap();
            let points = roots(dir.path(), layout);
            let err = serve(&image, &points, || -> io::Result<()> {
                for p in &points {
                    assert_ne!(p.metadata()?.dev(), device);
                    drop(File::open(p.join("stream"))?);
                }
                Err(io::Error::other("injected"))
            })
            .unwrap_err();
            assert_eq!(err.to_string(), "injected");
            // A non-empty mountpoint makes the daemon refuse to start.
            fs::write(points[0].join("busy"), b"x").unwrap();
            let refused = serve(&image, &points, || -> io::Result<()> { unreachable!() });
            assert!(refused.is_err());
            for p in &points {
                assert_eq!(p.metadata().unwrap().dev(), device);
            }
            assert_eq!(layout::verify(&image, layout).unwrap(), facts);
            assert_eq!(layout::digest(&image).unwrap(), digest);
        }
    }

    // Eight clients on one root saturate its workers. Two roots split them.
    #[test]
    #[ignore = "requires /dev/fuse"]
    fn saturated_and_grouped_mounts_reconcile_every_request() {
        let _counters = crate::probe::EXCLUSIVE.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let selected = matrix().into_iter().filter(|c| {
            c.fuse
                && c.clients == 8
                && !c.hot
                && matches!(c.layout, Layout::Frag16 | Layout::Group2)
        });
        let mut seen = 0;
        for case in selected {
            let rows = run_case(dir.path(), 5, 0, Scale::SMOKE, case).unwrap();
            let first = &rows[0];
            assert_eq!(
                (first.pass, first.scope.as_str(), first.reads),
                ("first", "all", 256)
            );
            if let Some(p) = first.probe {
                assert_eq!((p.jobs, p.replies, p.blocks), (256, 256, 256));
            }
            seen += 1;
        }
        assert_eq!(seen, 3);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
