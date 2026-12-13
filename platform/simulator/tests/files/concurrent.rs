// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exercise shared core access without changing the deterministic simulator.
//! Serialize only its trace update. A transfer may then remain outstanding.
use super::*;
use astrafs_core::{BlockDevice, FreshImage, ReadBlocks, SharedReadBlocks, journal::Phase};
use astrafs_simulator::SimError;
use std::{
    sync::{Mutex, RwLock, TryLockError, mpsc},
    thread,
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(5);
const W: usize = 13;

struct Pending {
    home: u64,
    scratch: usize,
    finish: mpsc::Sender<Result<(), SimError>>,
}

struct Device {
    sim: Mutex<Simulator>,
    gate: Option<mpsc::Sender<Pending>>,
}
impl Device {
    fn new(blocks: u64) -> Self {
        Self {
            sim: Mutex::new(Simulator::new(blocks).unwrap()),
            gate: None,
        }
    }
}

impl ReadBlocks for Device {
    type Error = SimError;
    fn capacity(&mut self) -> Result<u64, Self::Error> {
        self.sim.get_mut().unwrap().capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), Self::Error> {
        self.sim.get_mut().unwrap().read(block, out)
    }
}

impl BlockDevice for Device {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), Self::Error> {
        self.sim.get_mut().unwrap().write(block, data)
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.sim.get_mut().unwrap().flush()
    }
}

impl FreshImage for Device {
    fn claim_fresh(&mut self) -> Result<bool, Self::Error> {
        self.sim.get_mut().unwrap().claim_fresh()
    }
}

impl SharedReadBlocks for Device {
    fn read_shared(&self, block: u64, out: &mut Block) -> Result<(), Self::Error> {
        self.sim.lock().unwrap().read(block, out)?;
        if let Some(sender) = &self.gate {
            let (finish, wait) = mpsc::channel();
            sender
                .send(Pending {
                    home: block,
                    scratch: out.as_ptr() as usize,
                    finish,
                })
                .unwrap();
            wait.recv_timeout(WAIT).expect("read did not finish")?;
        }
        Ok(())
    }
}

#[test]
fn shared_reads_match_exclusive_reads_without_moving_the_cursor() {
    for version in 1..=3 {
        let mut d = Device::new(28);
        let mut p = Pool::<W>::default();
        let mut table = HandleTable::<2>::default();
        let mut fs = match version {
            1 => FileSystem::format(&mut d, ID, p.storage(), &mut table),
            2 => FileSystem::format_paged(&mut d, ID, p.storage(), &mut table),
            _ => FileSystem::format_incremental(&mut d, ID, p.storage(), &mut table),
        }
        .unwrap();
        let writer = fs.create(ROOT, b"x", Write).unwrap();
        let h = fs.open(ROOT, b"x", Read).unwrap();
        fs.write(writer, &[0xbc; B]).unwrap();
        fs.truncate(writer, 13).unwrap();
        fs.write_at(writer, 2 * B as u64 + 4, b"after").unwrap();
        fs.seek(h, 37).unwrap();
        let mut scratch = [0x55; B];
        let mut got = vec![0xea; 3 * B];
        let mut expected = got.clone();
        assert_eq!(
            fs.read_at_shared(writer, 0, &mut got, &mut scratch),
            Err(Error::AccessDenied)
        );
        for offset in [0, 11, 13, B as u64, 2 * B as u64 + 7, u64::MAX] {
            let n = fs.read_at(h, offset, &mut expected).unwrap();
            assert_eq!(fs.read_at_shared(h, offset, &mut got, &mut scratch), Ok(n));
            assert_eq!(got, expected);
            assert_eq!(fs.position(h), Ok(37));
        }
        fs.close(h).unwrap();
        let fresh = fs.open(ROOT, b"x", Read).unwrap();
        assert_eq!(
            fs.read_at_shared(h, 0, &mut got, &mut scratch),
            Err(Error::InvalidHandle)
        );
        assert_eq!(fs.read_at_shared(fresh, 0, &mut [], &mut scratch), Ok(0));
    }
}

#[test]
fn independent_inflight_buffers_pin_unlinked_storage_until_last_close() {
    let (send, recv) = mpsc::channel();
    // C=8, five metadata homes, exactly two file blocks.
    let mut d = Device::new(19);
    d.gate = Some(send);
    let mut p = Pool::<W>::default();
    let mut table = HandleTable::<2>::default();
    let mut fs = FileSystem::format_incremental(&mut d, ID, p.storage(), &mut table).unwrap();
    let h = fs.create(ROOT, b"old", ReadWrite).unwrap();
    fs.write(h, &[1; B]).unwrap();
    fs.write(h, &[2; B]).unwrap();
    fs.unlink(ROOT, b"old").unwrap();
    let next = fs.create(ROOT, b"new", ReadWrite).unwrap();
    assert_eq!(fs.free_blocks(), Ok(0));
    let session = RwLock::new(fs);
    thread::scope(|scope| {
        let launch = |i: u64| {
            let session = &session;
            scope.spawn(move || {
                let fs = session.read().unwrap();
                assert_eq!(fs.lookup(ROOT, b"old"), Err(MISSING));
                assert_eq!(fs.stat(h).unwrap().links, 0);
                let mut data = [0; B];
                assert_eq!(
                    fs.read_at_shared(h, i * B as u64, &mut data, &mut [0; B]),
                    Ok(B)
                );
                assert_eq!(data, [1 + i as u8; B]);
            })
        };
        let a = launch(0);
        let first = recv.recv_timeout(WAIT).unwrap();
        let b = launch(1);
        let second = recv.recv_timeout(WAIT).unwrap();
        assert_eq!((first.home, second.home), (17, 18));
        assert_ne!(first.scratch, second.scratch);
        assert!(matches!(session.try_write(), Err(TryLockError::WouldBlock)));
        second.finish.send(Ok(())).unwrap();
        b.join().unwrap();
        assert!(matches!(session.try_write(), Err(TryLockError::WouldBlock)));
        first.finish.send(Ok(())).unwrap();
        a.join().unwrap();
    });
    let mut fs = session.into_inner().unwrap();
    assert_eq!(fs.position(h), Ok((2 * B) as u64));
    fs.close(h).unwrap();
    assert_eq!(fs.free_blocks(), Ok(2));
    fs.write_at(next, 3, b"new").unwrap();
    let mut data = [0xff; 8];
    assert_eq!(fs.read_at(next, 0, &mut data), Ok(6));
    assert_eq!(&data[..6], b"\0\0\0new");
    assert_eq!(
        fs.read_at_shared(h, 0, &mut data, &mut [0; B]),
        Err(Error::InvalidHandle)
    );
}

#[test]
fn one_read_failure_rejects_a_late_completion_and_poisons_the_writer() {
    let (send, recv) = mpsc::channel();
    let mut d = Device::new(24);
    d.gate = Some(send);
    let mut p = Pool::<W>::default();
    let mut table = HandleTable::<1>::default();
    let mut fs = FileSystem::format_incremental(&mut d, ID, p.storage(), &mut table).unwrap();
    let h = fs.create(ROOT, b"x", ReadWrite).unwrap();
    fs.write(h, b"live").unwrap();
    let stopped = Err(Error::Journal(JournalError::ReopenRequired));
    thread::scope(|scope| {
        let read = || fs.read_at_shared(h, 0, &mut [0; 4], &mut [0; B]);
        let late = scope.spawn(read);
        let first = recv.recv_timeout(WAIT).unwrap();
        let failed = scope.spawn(read);
        let second = recv.recv_timeout(WAIT).unwrap();
        second.finish.send(Err(SimError::InjectedIo)).unwrap();
        assert_eq!(
            failed.join().unwrap(),
            Err(Error::Journal(JournalError::Io {
                phase: Phase::Read,
                source: SimError::InjectedIo
            }))
        );
        first.finish.send(Ok(())).unwrap();
        assert_eq!(late.join().unwrap(), stopped);
    });
    assert_eq!(
        fs.state(),
        JournalState::ReopenRequired { phase: Phase::Read }
    );
    assert_eq!(fs.read_at_shared(h, 0, &mut [0; 1], &mut [0; B]), stopped);
    assert_eq!(fs.read(h, &mut [0; 4]), stopped);
    assert_eq!(fs.write(h, b"oops"), stopped);
    assert_eq!(fs.sync(), Err(Error::Journal(JournalError::ReopenRequired)));
    assert_eq!(
        fs.close(h),
        Err(Error::Journal(JournalError::ReopenRequired))
    );
    let sim = d.sim.into_inner().unwrap();
    assert!(
        sim.trace()
            .ends_with(&[Operation::Flush, Operation::Read(17), Operation::Read(17)])
    );
    let mut sim = Simulator::reopen(sim.into_durable());
    let mut fs = FileSystem::reopen(&mut sim, p.storage(), &mut table).unwrap();
    let h = fs.open(ROOT, b"x", Read).unwrap();
    let mut data = [0; 4];
    assert_eq!(fs.read(h, &mut data), Ok(4));
    assert_eq!(&data, b"live");
}
