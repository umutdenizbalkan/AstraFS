// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! AFS-LINUX2 combined sparse schedule. Two shared mappings keep dirty
//! pages while a second descriptor writes elsewhere, the mapping's writer
//! closes, the file shrinks below a page boundary and regrows, and both
//! punch forms are refused. A byte oracle predicts every stable view.
//! Mapped stores stay on disjoint pages below the shortest EOF. The tail is
//! read through a mapping only at full length after every thread joined.
use super::{
    super::{File, Mounted, OpenOptions, fs, tempdir},
    Errno, SeekData, SeekHole, lseek64,
};
use super::{LEN, MARK, Mapping, SECOND, SHORT, TAIL};
use astrafs_core::BLOCK_SIZE;
use nix::{
    fcntl::{FallocateFlags as Flags, fallocate},
    libc,
};
use std::{
    collections::BTreeSet, os::unix::fs::FileExt, path::Path, sync::mpsc, thread, time::Duration,
};

const WAIT: Duration = Duration::from_secs(10);
const ROUNDS: u8 = 6;
const PRESSURE: usize = 32 * 1024 * 1024;

/// Deterministic nonzero byte values.
struct Seed(u32);

impl Seed {
    fn next(&mut self) -> u8 {
        // xorshift32
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 % 255) as u8 + 1
    }
}

/// Expected bytes up to EOF and the blocks written since their last discard.
struct Oracle {
    bytes: Vec<u8>,
    written: BTreeSet<usize>,
}

impl Oracle {
    fn write(&mut self, offset: usize, data: &[u8]) {
        self.bytes[offset..offset + data.len()].copy_from_slice(data);
        self.written
            .extend(offset / BLOCK_SIZE..(offset + data.len()).div_ceil(BLOCK_SIZE));
    }

    /// A mapped store reaches the daemon as its whole page.
    fn store(&mut self, offset: usize, value: u8) {
        self.bytes[offset] = value;
        self.written.insert(offset / BLOCK_SIZE);
    }

    fn resize(&mut self, len: usize) {
        if len < self.bytes.len() {
            self.written.retain(|block| block * BLOCK_SIZE < len);
        }
        self.bytes.resize(len, 0);
    }
}

/// Compare a direct read and a SEEK_DATA/SEEK_HOLE copy with the oracle,
/// including the exact EOF. Each call is one stable observation.
fn compare(file: &File, oracle: &Oracle, stage: &str) {
    let expected = &oracle.bytes;
    let eof = expected.len();
    assert_eq!(file.metadata().unwrap().len(), eof as u64, "{stage}: size");
    let mut direct = vec![0xa5; eof + 1];
    let mut done = 0;
    while done < direct.len() {
        match file.read_at(&mut direct[done..], done as u64).unwrap() {
            0 => break,
            n => done += n,
        }
    }
    assert_eq!(done, eof, "{stage}: read past EOF");
    direct.truncate(eof);
    if let Some(at) = direct.iter().zip(expected).position(|(a, b)| a != b) {
        panic!(
            "{stage}: byte {at} is {}, expected {}",
            direct[at], expected[at]
        );
    }
    let mut copy = vec![0; eof];
    let mut pos = 0;
    loop {
        let start = match lseek64(file, pos, SeekData) {
            Err(Errno::ENXIO) => break,
            result => result.unwrap(),
        };
        let end = lseek64(file, start, SeekHole).unwrap();
        assert!(pos <= start && start < end && end <= eof as i64, "{stage}");
        file.read_exact_at(&mut copy[start as usize..end as usize], start as u64)
            .unwrap();
        pos = end;
    }
    assert!(copy == *expected, "{stage}: sparse copy differs");
    // Data below EOF, an implicit hole at EOF and nothing beyond it.
    assert_eq!(lseek64(file, 0, SeekHole), Ok(eof as i64), "{stage}");
    for mode in [SeekData, SeekHole] {
        assert_eq!(lseek64(file, eof as i64, mode), Err(Errno::ENXIO));
    }
}

/// Both punch forms fail without changing size or bytes.
fn refuse_punches(file: &File, oracle: &Oracle, stage: &str) {
    let flags = Flags::FALLOC_FL_PUNCH_HOLE | Flags::FALLOC_FL_KEEP_SIZE;
    for (start, len) in [(MARK - MARK % BLOCK_SIZE, BLOCK_SIZE), (TAIL - 1, 2)] {
        assert_eq!(
            fallocate(file, flags, start as i64, len as i64),
            Err(Errno::EOPNOTSUPP)
        );
        compare(file, oracle, stage);
    }
}

/// Memory-controller counters for this process: cgroup v2 events, or the
/// v1 limit, failure count, peak usage and page-out count. None if hidden.
fn memory_events() -> Option<String> {
    let groups = fs::read_to_string("/proc/self/cgroup").ok()?;
    let read = |path: String| fs::read_to_string(path).ok();
    if let Some(path) = groups.lines().find_map(|l| l.strip_prefix("0::"))
        && let Some(events) = read(format!("/sys/fs/cgroup{path}/memory.events"))
    {
        return Some(events.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    let path = groups
        .lines()
        .find_map(|l| l.split_once(":memory:").map(|(_, p)| p))?;
    let dir = format!("/sys/fs/cgroup/memory{path}");
    let value = |name: &str| read(format!("{dir}/{name}")).map(|v| v.trim().to_owned());
    let stat = read(format!("{dir}/memory.stat"))?;
    let pgpgout = stat
        .lines()
        .find_map(|l| l.strip_prefix("pgpgout "))
        .unwrap_or("?");
    Some(format!(
        "limit={} failcnt={} max_usage={} pgpgout={pgpgout}",
        value("memory.limit_in_bytes")?,
        value("memory.failcnt")?,
        value("memory.max_usage_in_bytes")?,
    ))
}

fn check_offline(image: &Path, oracle: &Oracle) {
    let before = fs::read(image).unwrap();
    let reports = astrafs_linux::fsck_volume(image).unwrap();
    assert_eq!(fs::read(image).unwrap(), before, "check changed bytes");
    assert_eq!(
        reports[0].accounting.allocated_blocks as usize,
        oracle.written.len()
    );
}

#[test]
#[ignore = "requires /dev/fuse"]
fn combined_sparse_schedule_matches_the_byte_oracle_in_both_cache_modes() {
    for writeback in [false, true] {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("mnt");
        fs::create_dir(&dir).unwrap();
        let image = tmp.path().join("image");
        astrafs_linux::format_incremental(&image, 128, [0x5c; 16]).unwrap();
        let path = dir.join("mapped");
        let mut seed = Seed(0x4c49_4e32 ^ u32::from(writeback));
        let mut oracle = Oracle {
            bytes: vec![0; LEN],
            written: BTreeSet::new(),
        };
        let pressure_before = memory_events();
        let mount = Mounted::start(&image, &dir, writeback);
        {
            let writer = File::create_new(&path).unwrap();
            writer.set_len(LEN as u64).unwrap();
            writer.write_all_at(b"head", 0).unwrap();
            writer.write_all_at(b"T", TAIL as u64).unwrap();
            oracle.write(0, b"head");
            oracle.write(TAIL, b"T");
            writer.sync_all().unwrap();
            let rw = || OpenOptions::new().read(true).write(true).open(&path);
            let peer = rw().unwrap();
            let resizer = OpenOptions::new().write(true).open(&path).unwrap();
            let reader = File::open(&path).unwrap();
            let first = Mapping::map(&writer).unwrap();
            let mut writer = Some(writer);
            // A fixed working set. Report pressure separately from its size.
            let mut pressure = vec![0u8; PRESSURE];
            compare(&reader, &oracle, "start");
            for round in 1..=ROUNDS {
                for page in pressure.chunks_mut(BLOCK_SIZE) {
                    page[0] = round;
                }
                std::hint::black_box(&pressure);
                // Full length and no competing access: the tail is valid.
                assert_eq!(first.tail(), oracle.bytes[TAIL], "round {round} tail");
                let (a, b, c) = (seed.next(), seed.next(), seed.next());
                let (ready, wait_ready) = mpsc::channel();
                let (go, wait_go) = mpsc::channel();
                let (done, wait_done) = mpsc::channel();
                thread::scope(|scope| {
                    let file = &peer;
                    // The guard cannot cross threads. Its dirty page outlives
                    // the unmap and stays in the page cache until the sync.
                    scope.spawn(move || {
                        let second = Mapping::map(file).unwrap();
                        ready.send(()).unwrap();
                        wait_go.recv_timeout(WAIT).unwrap();
                        second.store(true, b);
                        done.send(()).unwrap();
                    });
                    wait_ready.recv_timeout(WAIT).unwrap();
                    first.store(false, a);
                    go.send(()).unwrap();
                    // Independent descriptor writes on other pages.
                    peer.write_all_at(&[c; 7], (4 * BLOCK_SIZE + usize::from(round)) as u64)
                        .unwrap();
                    peer.write_all_at(&[c ^ 0x5a], 100 + u64::from(round))
                        .unwrap();
                    wait_done.recv_timeout(WAIT).unwrap();
                });
                oracle.store(MARK, a);
                oracle.store(SECOND, b);
                oracle.write(4 * BLOCK_SIZE + usize::from(round), &[c; 7]);
                oracle.write(100 + usize::from(round), &[c ^ 0x5a]);
                // Synchronized point with two dirty mapped pages.
                compare(&reader, &oracle, "dirty");
                if round % 2 == 1 {
                    refuse_punches(&peer, &oracle, "refused while dirty");
                }
                if round == 2 {
                    // Close the writer while its mapping still holds dirty data.
                    drop(writer.take());
                    compare(&reader, &oracle, "writer closed");
                }
                // One msync covers both dirty pages of the file.
                first.sync().unwrap();
                peer.sync_all().unwrap();
                compare(&reader, &oracle, "msync and fsync");
                if round % 2 == 0 {
                    refuse_punches(&peer, &oracle, "refused after sync");
                }
                // Shrink across the page boundary below TAIL, then regrow.
                resizer.set_len(SHORT as u64).unwrap();
                oracle.resize(SHORT);
                compare(&reader, &oracle, "shrunk");
                resizer.set_len(LEN as u64).unwrap();
                oracle.resize(LEN);
                compare(&reader, &oracle, "regrown");
                assert_eq!(first.tail(), 0, "old tail reappeared in round {round}");
                // Reuse the discarded range across the same boundary.
                let d = seed.next();
                peer.write_all_at(&[d; 11], (TAIL - 5) as u64).unwrap();
                oracle.write(TAIL - 5, &[d; 11]);
                compare(&reader, &oracle, "reused");
                peer.sync_all().unwrap();
            }
            drop(pressure);
            assert_eq!(first.tail(), oracle.bytes[TAIL]);
            first.sync().unwrap();
            peer.sync_all().unwrap();
            compare(&reader, &oracle, "final");
        }
        mount.finish();
        println!(
            "LINUX2_SPARSE mode={} rounds={ROUNDS} working_set={PRESSURE} memory_events_before={pressure_before:?} memory_events_after={:?}",
            if writeback {
                "writeback"
            } else {
                "write-through"
            },
            memory_events()
        );
        check_offline(&image, &oracle);
        let mount = Mounted::start(&image, &dir, writeback);
        compare(&File::open(&path).unwrap(), &oracle, "remounted");

        // ENOSPC: open holes under both mappings, fill the volume, then
        // dirty them. Only the first reporter is asserted. The kernel can
        // keep the refused bytes in its cache and report the error once per
        // open file description. The surviving image must match the oracle.
        let free;
        {
            let rw = || OpenOptions::new().read(true).write(true).open(&path);
            let file = rw().unwrap();
            let other = rw().unwrap();
            let boundary = MARK - MARK % BLOCK_SIZE;
            file.set_len(boundary as u64).unwrap();
            file.set_len(LEN as u64).unwrap();
            oracle.resize(boundary);
            oracle.resize(LEN);
            file.sync_all().unwrap();
            free = nix::sys::statvfs::statvfs(&dir).unwrap().blocks_free() as usize;
            let fill = File::create_new(dir.join("fill")).unwrap();
            fill.write_all_at(&vec![0x46; free * BLOCK_SIZE], 0)
                .unwrap();
            fill.sync_all().unwrap();
            let first = Mapping::map(&file).unwrap();
            let second = Mapping::map(&other).unwrap();
            first.store(false, b'N');
            second.store(true, b'S');
            let errno = |r: std::io::Result<()>| r.err().and_then(|e| e.raw_os_error());
            assert_eq!(errno(first.sync()), Some(libc::ENOSPC));
            let later = [
                ("msync again", errno(first.sync())),
                ("other mapping", errno(second.sync())),
                ("same description", errno(file.sync_all())),
                ("independent description", errno(other.sync_all())),
            ];
            let mut cached = [0];
            other.read_exact_at(&mut cached, MARK as u64).unwrap();
            println!(
                "LINUX2_SPARSE_ENOSPC mode={} later={later:?} cached_mark={}",
                if writeback {
                    "writeback"
                } else {
                    "write-through"
                },
                cached[0]
            );
        }
        let (code, log) = mount.stop();
        assert_eq!(
            code,
            Some(0),
            "space exhaustion must not stop the session: {log}"
        );
        let before = fs::read(&image).unwrap();
        let reports = astrafs_linux::fsck_volume(&image).unwrap();
        assert_eq!(fs::read(&image).unwrap(), before, "check changed bytes");
        assert_eq!(reports[0].inspection.free_blocks, 0);
        assert_eq!(
            reports[0].accounting.allocated_blocks as usize,
            oracle.written.len() + free
        );
        let mount = Mounted::start(&image, &dir, writeback);
        compare(&File::open(&path).unwrap(), &oracle, "after ENOSPC remount");
        mount.finish();
    }
}
