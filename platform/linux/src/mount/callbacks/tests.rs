// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::*;
use crate::{Image, Workspace, format_incremental};
use tempfile::tempdir;

#[test]
fn copy_limits_apply_before_dispatch_and_raw_names_survive_reuse() {
    let mut name = [0xfe; astrafs_core::MAX_NAME_LEN];
    let saved = owned_name(OsStr::from_bytes(&name)).unwrap();
    name.fill(0);
    assert_eq!(saved.as_bytes(), [0xfe; astrafs_core::MAX_NAME_LEN]);
    assert_eq!(
        owned_name(OsStr::from_bytes(&[1; astrafs_core::MAX_NAME_LEN + 1])),
        Err(libc::ENAMETOOLONG)
    );
    assert_eq!(owned_bytes(&[0; 2], 1, libc::EFBIG), Err(libc::EFBIG));
    assert!(owned_bytes(&[], 0, libc::EFBIG).unwrap().is_empty());
}

#[test]
fn failed_transport_drains_owned_commands_and_outstanding_reads_in_order() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("image");
    format_incremental(&path, 64, [4; 16]).unwrap();
    let mut image = Image::open(&path).unwrap();
    let mut workspace = Workspace::default();
    let mut fs = workspace.reopen(&mut image).unwrap();
    let mut adapter = Adapter::new(&mut fs, CacheMode::WriteThrough).unwrap();
    let (attr, fh) = adapter
        .create_file(1, OsStr::new("x"), libc::O_RDWR)
        .unwrap();
    let ino = attr.ino.0;
    let (done, completions) = mpsc::channel();
    let result = readers::run(adapter, |d| {
        run(d, |server| {
            let (send, wait) = mpsc::channel();
            let mut payload = *b"before";
            let bytes = owned_bytes(&payload, server.max_write as usize, libc::EFBIG).unwrap();
            server.dispatch(move |d| {
                // Model fuser reusing its receive buffer as soon as write returns.
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                let mut w = d.exclusive().unwrap();
                assert_eq!(w.write_file(ino, fh, 0, &bytes, false), Ok(6));
            });
            payload.fill(0);
            send.send(()).unwrap();
            server.dispatch(move |d| {
                d.submit(
                    readers::Read {
                        ino,
                        fh,
                        offset: 0,
                        size: 64,
                    },
                    move |bytes| {
                        assert_eq!(bytes.unwrap(), b"before");
                        done.send(()).unwrap();
                    },
                );
            });
            server.dispatch(move |d| {
                let mut w = d.exclusive().unwrap();
                completions.try_recv().unwrap();
                w.resize(ino, Some(fh), 2).unwrap();
                w.release_file(ino, fh).unwrap();
                w.forget_refs(ino, 1);
            });
            Err(io::Error::from_raw_os_error(libc::EINTR))
        })
    });
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EINTR));
    let handle = fs.open(InodeId::ROOT, b"x", Access::Read).unwrap();
    let mut bytes = [0; 8];
    assert_eq!(fs.read(handle, &mut bytes).unwrap(), 2);
    assert_eq!(&bytes[..2], b"be");
    fs.close(handle).unwrap();
}

// Each read below is handed off while its worker cannot take a guard yet.
// The tickets and the reply attempt follow the read callback exactly.
#[cfg(feature = "deferred-admission")]
#[test]
fn interrupted_and_abandoned_reads_keep_one_reply_while_admission_is_pending() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("image");
    format_incremental(&path, 64, [6; 16]).unwrap();
    let mut image = Image::open(&path).unwrap();
    let mut workspace = Workspace::default();
    let mut fs = workspace.reopen(&mut image).unwrap();
    let mut adapter = Adapter::new(&mut fs, CacheMode::WriteThrough).unwrap();
    let (attr, fh) = adapter
        .create_file(1, OsStr::new("x"), libc::O_RDWR)
        .unwrap();
    adapter
        .write_file(attr.ino.0, fh, 0, b"before", false)
        .unwrap();
    let read = readers::Read {
        ino: attr.ino.0,
        fh,
        offset: 0,
        size: 64,
    };
    let pending = Arc::new(Pending::<mpsc::Sender<Result<Vec<u8>>>>::default());
    let completed = Arc::new(AtomicUsize::new(0));
    let (answer, answers) = mpsc::channel();
    let submit = |d: &mut readers::Dispatcher<'_, Adapter<'_, '_, '_>>, id, reply| {
        let ticket = pending.register(RequestId(id), reply).unwrap();
        let completed = completed.clone();
        d.submit(read, move |result| {
            if let Some(reply) = ticket.take() {
                let _ = reply.send(result.map(<[u8]>::to_vec));
            }
            completed.fetch_add(1, Ordering::Release);
        });
    };
    readers::run(adapter, |mut d| {
        let session = d.lock();
        let held = session.write().unwrap();
        submit(&mut d, 11, answer.clone());
        // This client goes away before its worker can reply.
        let (lost, gone) = mpsc::channel();
        drop(gone);
        submit(&mut d, 12, lost);
        // The interrupt takes the first reply. The kernel reuses its ID.
        let interrupted = pending.interrupt(RequestId(11)).unwrap();
        interrupted.send(Err(libc::EINTR)).unwrap();
        submit(&mut d, 11, answer.clone());
        let (entered, waiting) = mpsc::channel();
        thread::scope(|s| {
            // The writer must collect all three admissions before its guard.
            let writer = s.spawn(|| {
                entered.send(()).unwrap();
                let _guard = d.exclusive().unwrap();
                completed.load(Ordering::Acquire)
            });
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(completed.load(Ordering::Acquire), 0);
            drop(held);
            assert_eq!(writer.join().unwrap(), 3);
        });
        // Only the interrupt and the reused ID's read reached the client.
        assert_eq!(
            answers.try_iter().collect::<Vec<_>>(),
            [Err(libc::EINTR), Ok(b"before".to_vec())]
        );
        for id in [11, 12] {
            assert!(pending.interrupt(RequestId(id)).is_none());
        }
        // Teardown with an admission still pending drains that read too.
        let held = session.write().unwrap();
        submit(&mut d, 13, answer.clone());
        drop(d);
        drop(held);
        Ok(())
    })
    .unwrap();
    assert_eq!(completed.load(Ordering::Acquire), 4);
    assert_eq!(
        answers.try_iter().collect::<Vec<_>>(),
        [Ok(b"before".to_vec())]
    );
}
