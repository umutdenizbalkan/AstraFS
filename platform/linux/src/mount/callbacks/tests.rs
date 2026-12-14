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
