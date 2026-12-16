// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::*;
use crate::{CacheMode, Image, Workspace, format_incremental};
use astrafs_core::InodeId;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    sync::{
        TryLockError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::tempdir;

const WAIT: Duration = Duration::from_secs(5);
type Dispatch<'g, 's, 'd, 'a> = Dispatcher<'g, Adapter<'s, 'd, 'a>>;

fn session(test: impl FnOnce(Dispatch<'_, '_, '_, '_>, Read)) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("volume");
    format_incremental(&path, 64, [3; 16]).unwrap();
    let mut image = Image::open(&path).unwrap();
    let mut work = Workspace::default();
    let mut fs = work.reopen(&mut image).unwrap();
    let mut adapter = Adapter::new(&mut fs, CacheMode::WriteThrough).unwrap();
    let (attr, fh) = adapter
        .create_file(1, OsStr::new("x"), libc::O_RDWR)
        .unwrap();
    let ino = attr.ino.0;
    for i in 0..WORKERS {
        adapter
            .write_file(
                ino,
                fh,
                (i * BLOCK_SIZE) as i64,
                &[1 + i as u8; BLOCK_SIZE],
                false,
            )
            .unwrap();
    }
    run(adapter, |d| {
        test(
            d,
            Read {
                ino,
                fh,
                offset: 0,
                size: BLOCK_SIZE as u32,
            },
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn all_workers_keep_distinct_buffers_and_release_before_the_next_writer() {
    session(|mut d, request| {
        let (tx, rx) = mpsc::channel();
        let mut unblock = Vec::new();
        let completed = Arc::new(AtomicUsize::new(0));
        for i in 0..WORKERS {
            let (release, wait) = mpsc::channel();
            unblock.push(release);
            let tx = tx.clone();
            let count = completed.clone();
            d.submit(
                Read {
                    offset: (i * BLOCK_SIZE) as i64,
                    ..request
                },
                move |result| {
                    let bytes = result.unwrap();
                    tx.send(bytes.as_ptr() as usize).unwrap();
                    wait.recv_timeout(WAIT).unwrap();
                    assert_eq!(bytes, &[1 + i as u8; BLOCK_SIZE]);
                    count.fetch_add(1, Ordering::Release);
                },
            );
        }
        let buffers: BTreeSet<_> = (0..WORKERS)
            .map(|_| rx.recv_timeout(WAIT).unwrap())
            .collect();
        assert_eq!(buffers.len(), WORKERS);
        assert!(matches!(
            d.session.try_write(),
            Err(TryLockError::WouldBlock)
        ));
        let (enter, waiting) = mpsc::channel();
        thread::scope(|s| {
            // The dispatcher blocks at this writer. No later read can
            // barge in between the reservation and the exclusive guard.
            s.spawn(|| {
                enter.send(()).unwrap();
                let mut writer = d.exclusive().unwrap();
                assert_eq!(completed.load(Ordering::Acquire), WORKERS);
                writer.resize(request.ino, Some(request.fh), 0).unwrap();
                writer
                    .write_file(request.ino, request.fh, 0, b"after", false)
                    .unwrap();
            });
            waiting.recv_timeout(WAIT).unwrap();
            for release in unblock.into_iter().rev() {
                release.send(()).unwrap();
            }
        });
        let (tx, rx) = mpsc::channel();
        d.submit(request, move |result| {
            tx.send(result.unwrap().to_vec()).unwrap()
        });
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), b"after");
    });
}

#[test]
fn abandoned_reply_cannot_reach_a_reused_handle_or_keep_the_group_locked() {
    session(|mut d, request| {
        let (client, receiver) = mpsc::channel::<Vec<u8>>();
        drop(receiver);
        let (tx, rx) = mpsc::channel();
        d.submit(request, move |result| {
            assert!(client.send(result.unwrap().to_vec()).is_err());
            tx.send(()).unwrap();
        });
        {
            let mut writer = d.exclusive().unwrap();
            rx.try_recv().unwrap();
            writer.fs.unlink(InodeId::ROOT, b"x").unwrap();
            writer.release_file(request.ino, request.fh).unwrap();
            writer.forget_refs(request.ino, 1);
            let (_, fh) = writer
                .create_file(1, OsStr::new("y"), libc::O_RDWR)
                .unwrap();
            assert_ne!(request.fh, fh);
        }
        let (tx, rx) = mpsc::channel();
        for (r, error) in [
            (request, libc::EBADF),
            (
                Read {
                    ino: request.ino + 1,
                    ..request
                },
                libc::EBADF,
            ),
        ] {
            let tx = tx.clone();
            d.submit(r, move |result| tx.send(result.unwrap_err()).unwrap());
            assert_eq!(rx.recv_timeout(WAIT).unwrap(), error);
        }
    });
}

#[test]
fn shutdown_drains_admitted_reads_and_never_reuses_a_reply() {
    let count = Arc::new(AtomicUsize::new(0));
    let completed = count.clone();
    session(|mut d, request| {
        // No caller waits for individual completions. Returning from serve
        // must still wait until the last worker finishes with its storage.
        for i in 0..64 {
            let count = count.clone();
            let request = Read {
                size: if i % 2 == 0 { 17 } else { u32::MAX },
                ..request
            };
            d.submit(request, move |result| {
                if i % 2 == 0 {
                    assert_eq!(result.unwrap(), [1; 17]);
                } else {
                    assert_eq!(result.unwrap_err(), libc::EINVAL);
                }
                count.fetch_add(1, Ordering::Release);
            });
        }
    });
    assert_eq!(completed.load(Ordering::Acquire), 64);
}

#[test]
fn saturated_pool_backpressures_the_next_read_and_drains_on_serve_error() {
    let (done, observed) = mpsc::channel();
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    format_incremental(&path, 64, [1; 16]).unwrap();
    let mut image = Image::open(&path).unwrap();
    let mut work = Workspace::default();
    let mut fs = work.reopen(&mut image).unwrap();
    let mut adapter = Adapter::new(&mut fs, CacheMode::WriteThrough).unwrap();
    let (attr, fh) = adapter
        .create_file(1, OsStr::new("y"), libc::O_RDWR)
        .unwrap();
    adapter
        .write_file(attr.ino.0, fh, 0, b"safe", false)
        .unwrap();
    let request = Read {
        ino: attr.ino.0,
        fh,
        offset: 0,
        size: 32,
    };
    let result = run(adapter, |mut d| {
        let mut releases = Vec::new();
        for _ in 0..WORKERS {
            let (release, wait) = mpsc::channel();
            releases.push(release);
            let done = done.clone();
            d.submit(request, move |bytes| {
                assert_eq!(bytes.unwrap(), b"safe");
                wait.recv_timeout(WAIT).unwrap();
                done.send(()).unwrap();
            });
        }
        let (started, waiting) = mpsc::channel();
        let (submitted, accepted) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                started.send(()).unwrap();
                d.submit(request, move |bytes| {
                    assert_eq!(bytes.unwrap(), b"safe");
                    done.send(()).unwrap();
                });
                submitted.send(()).unwrap();
            });
            waiting.recv_timeout(WAIT).unwrap();
            assert_eq!(accepted.try_recv(), Err(mpsc::TryRecvError::Empty));
            releases.pop().unwrap().send(()).unwrap();
            accepted.recv_timeout(WAIT).unwrap();
            for release in releases {
                release.send(()).unwrap();
            }
        });
        Err(io::Error::from_raw_os_error(libc::EINTR))
    });
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EINTR));
    assert_eq!(observed.try_iter().count(), WORKERS + 1);
    fs.sync().unwrap();
}

#[test]
fn refused_admission_still_confirms_and_the_error_stays_sticky() {
    session(|mut d, request| {
        // A panic under the exclusive guard poisons the session for good.
        let session = d.session;
        thread::scope(|s| {
            let poison = s.spawn(|| {
                let _guard = session.write().unwrap();
                panic!("poison the session for this test");
            });
            assert!(poison.join().is_err());
        });
        for _ in 0..2 {
            let (tx, rx) = mpsc::channel();
            d.submit(request, move |result| tx.send(result.unwrap_err()).unwrap());
            assert_eq!(rx.recv_timeout(WAIT).unwrap(), libc::EIO);
            // The worker confirmed despite its error, so this cannot hang.
            assert_eq!(d.exclusive().err(), Some(libc::EIO));
        }
    });
}

#[cfg(feature = "deferred-admission")]
#[test]
fn a_writer_collects_every_deferred_admission_before_its_guard() {
    session(|mut d, request| {
        // Holding the exclusive side here delays every worker's guard.
        let session = d.session;
        let held = session.write().unwrap();
        let completed = Arc::new(AtomicUsize::new(0));
        for i in 0..WORKERS {
            let count = completed.clone();
            d.submit(
                Read {
                    offset: (i * BLOCK_SIZE) as i64,
                    ..request
                },
                move |result| {
                    assert_eq!(result.unwrap(), &[1 + i as u8; BLOCK_SIZE]);
                    count.fetch_add(1, Ordering::Release);
                },
            );
            // The handoff returned before this worker could take its guard.
            assert_eq!(d.unconfirmed.len(), i + 1);
        }
        let (entered, waiting) = mpsc::channel();
        let (granted, writer) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| {
                entered.send(()).unwrap();
                let _guard = d.exclusive().unwrap();
                granted.send(completed.load(Ordering::Acquire)).unwrap();
            });
            waiting.recv_timeout(WAIT).unwrap();
            assert_eq!(writer.try_recv(), Err(mpsc::TryRecvError::Empty));
            drop(held);
            // Every earlier read held its guard first, so all four replied.
            assert_eq!(writer.recv_timeout(WAIT).unwrap(), WORKERS);
        });
        assert!(d.unconfirmed.is_empty());
    });
}

#[cfg(feature = "deferred-admission")]
#[test]
fn deferred_admissions_stay_bounded_and_survive_dispatcher_loss() {
    let completed = Arc::new(AtomicUsize::new(0));
    let count = completed.clone();
    session(|mut d, request| {
        // Without a writer, confirmations are pruned at each handoff.
        for _ in 0..256 {
            let count = count.clone();
            d.submit(request, move |result| {
                assert_eq!(result.unwrap(), [1; BLOCK_SIZE]);
                count.fetch_add(1, Ordering::Release);
            });
            assert!(d.unconfirmed.len() <= WORKERS);
        }
        drop(d.exclusive().unwrap());
        assert!(d.unconfirmed.is_empty());
        // Drop the dispatcher while a read waits for its guard. The worker
        // still answers once, and the scoped joins wait for it.
        let session = d.session;
        let held = session.write().unwrap();
        let count = count.clone();
        d.submit(request, move |result| {
            assert_eq!(result.unwrap(), [1; BLOCK_SIZE]);
            count.fetch_add(1, Ordering::Release);
        });
        assert_eq!(d.unconfirmed.len(), 1);
        drop(d);
        drop(held);
    });
    assert_eq!(completed.load(Ordering::Acquire), 257);
}

// Two group sessions of one image, each with its own dispatcher and lock.
#[cfg(feature = "deferred-admission")]
#[test]
fn a_pending_admission_in_one_group_never_holds_back_another() {
    use crate::{GroupVolume, format_grouped};
    let dir = tempdir().unwrap();
    let path = dir.path().join("pair");
    format_grouped(&path, 130, [5; 16], 2).unwrap();
    let volume = GroupVolume::open(&path).unwrap();
    let mut writers = volume.try_claim(&[1, 2]).unwrap();
    let [a, b] = writers.as_mut_slice() else {
        unreachable!()
    };
    let (mut wa, mut wb) = (Workspace::default(), Workspace::default());
    let (mut fa, mut fb) = (a.reopen(&mut wa).unwrap(), b.reopen(&mut wb).unwrap());
    let open = |adapter: &mut Adapter<'_, '_, '_>, byte| {
        let (attr, fh) = adapter
            .create_file(1, OsStr::new("x"), libc::O_RDWR)
            .unwrap();
        adapter
            .write_file(attr.ino.0, fh, 0, &[byte; BLOCK_SIZE], false)
            .unwrap();
        Read {
            ino: attr.ino.0,
            fh,
            offset: 0,
            size: BLOCK_SIZE as u32,
        }
    };
    let mut first = Adapter::new(&mut fa, CacheMode::WriteThrough).unwrap();
    let mut second = Adapter::new(&mut fb, CacheMode::WriteThrough).unwrap();
    let (one, two) = (open(&mut first, 1), open(&mut second, 2));
    run(first, |mut d1| {
        run(second, |mut d2| {
            // Group 1's read cannot take its guard, so it stays unconfirmed.
            let session = d1.session;
            let held = session.write().unwrap();
            let done = Arc::new(AtomicUsize::new(0));
            let count = done.clone();
            d1.submit(one, move |result| {
                assert_eq!(result.unwrap(), [1; BLOCK_SIZE]);
                count.fetch_add(1, Ordering::Release);
            });
            assert_eq!(d1.unconfirmed.len(), 1);
            let (entered, waiting) = mpsc::channel();
            thread::scope(|s| {
                // Group 1's writer now waits for that confirmation.
                let writer = s.spawn(|| {
                    entered.send(()).unwrap();
                    let _guard = d1.exclusive().unwrap();
                    done.load(Ordering::Acquire)
                });
                waiting.recv_timeout(WAIT).unwrap();
                // Group 2 reads, writes and reads its change meanwhile.
                let (tx, seen) = mpsc::channel();
                let reply = tx.clone();
                d2.submit(two, move |result| {
                    reply.send(result.unwrap().to_vec()).unwrap()
                });
                assert_eq!(seen.recv_timeout(WAIT).unwrap(), [2; BLOCK_SIZE]);
                d2.exclusive()
                    .unwrap()
                    .write_file(two.ino, two.fh, 0, b"own", false)
                    .unwrap();
                assert!(d2.unconfirmed.is_empty());
                d2.submit(Read { size: 3, ..two }, move |result| {
                    tx.send(result.unwrap().to_vec()).unwrap()
                });
                assert_eq!(seen.recv_timeout(WAIT).unwrap(), b"own");
                // Group 1's read and writer still wait on group 1 alone.
                assert!(!writer.is_finished());
                assert_eq!(done.load(Ordering::Acquire), 0);
                drop(held);
                assert_eq!(writer.join().unwrap(), 1);
            });
            assert!(d1.unconfirmed.is_empty());
            Ok(())
        })
    })
    .unwrap();
}
