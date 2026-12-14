// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::*;
use tempfile::tempdir;

fn read(a: &Adapter<'_, '_, '_>, ino: u64, fh: u64, offset: i64, size: u32) -> Result<Vec<u8>> {
    let mut buffers = readers::Buffers::default();
    a.read_file(
        readers::Read {
            ino,
            fh,
            offset,
            size,
        },
        &mut buffers,
    )
    .map(|v| v.to_vec())
}

fn session(mode: CacheMode, test: impl FnOnce(&mut Adapter<'_, '_, '_>)) {
    let tmp = tempdir().unwrap();
    let file = tmp.path().join("volume");
    crate::format(&file, 128, [7; 16]).unwrap();
    let mut image = Image::open(file).unwrap();
    let mut work = Workspace::default();
    let mut fs = work.reopen(&mut image).unwrap();
    let mut a = Adapter::new(&mut fs, mode).unwrap();
    test(&mut a);
}

#[test]
fn lookup_and_open_lifetimes_are_independent() {
    session(CacheMode::WriteThrough, |a| {
        let initial = a.fs.free_blocks().unwrap();
        let (attr, fh) = a.create_file(1, OsStr::new("x"), libc::O_RDWR).unwrap();
        let ino = attr.ino.0;
        a.write_file(ino, fh, 0, b"held", false).unwrap();
        a.remember(id(ino).unwrap()).unwrap();
        a.release_file(ino, fh).unwrap();
        a.fs.unlink(InodeId::ROOT, b"x").unwrap();
        assert_eq!(a.attr(ino).unwrap().nlink, 0);
        assert_eq!(read(a, ino, fh, 0, 4), Err(libc::EBADF));
        a.forget_refs(ino, 1);
        assert_eq!(a.fs.free_blocks().unwrap(), initial - 1);
        let again = a.open_file(ino, libc::O_RDONLY).unwrap();
        a.forget_refs(ino, 1);
        assert_eq!(read(a, ino, again, 0, 4).unwrap(), b"held");
        assert_eq!(
            a.write_file(ino, again, 0, b"oops", false),
            Err(libc::EBADF)
        );
        a.release_file(ino, again).unwrap();
        assert_eq!(a.fs.free_blocks().unwrap(), initial);
        assert_eq!(a.attr(ino), Err(libc::ENOENT));
    });
}

#[test]
fn directory_streams_keep_stable_cookies_and_removed_attributes() {
    session(CacheMode::WriteThrough, |a| {
        let d = a.fs.mkdir(InodeId::ROOT, b"dir").unwrap();
        a.remember(d).unwrap();
        let root_handle = a.open_directory(1).unwrap();
        let dir_handle = a.open_directory(d.get()).unwrap();
        a.fs.rmdir(InodeId::ROOT, b"dir").unwrap();
        assert_eq!(a.directory(1, root_handle).unwrap()[2].2, "dir");
        assert_eq!(a.attr(d.get()).unwrap().nlink, 0);
        a.forget_refs(d.get(), 1);
        assert_eq!(a.attr(d.get()).unwrap().nlink, 0);
        a.opens.remove(&dir_handle);
        assert_eq!(a.attr(d.get()), Err(libc::ENOENT));
    });
}

#[test]
fn negotiated_request_limit_allows_unaligned_full_payload() {
    session(CacheMode::WriteThrough, |a| {
        let (attr, fh) = a.create_file(1, OsStr::new("x"), libc::O_RDWR).unwrap();
        let ino = attr.ino.0;
        let limit = a.max_write as usize;
        assert_eq!(limit, 128 * 1024);
        let data = vec![5; limit];
        assert_eq!(a.write_file(ino, fh, 4095, &data, false), Ok(limit as u32));
        let before = a.fs.state();
        assert_eq!(
            a.write_file(ino, fh, 4095, &vec![6; limit + 1], false),
            Err(libc::EFBIG)
        );
        assert_eq!(a.write_file(ino, fh, -1, b"x", false), Err(libc::EINVAL));
        assert_eq!(
            a.write_file(ino, fh, i64::MAX, b"x", false),
            Err(libc::EFBIG)
        );
        assert_eq!(a.fs.state(), before);
        assert_eq!(read(a, ino, fh, 4095, a.max_write).unwrap(), data);
        assert_eq!(read(a, ino + 1, fh, 0, 1), Err(libc::EBADF));
    });
}

#[test]
fn partial_page_reads_through_write_only_handles_require_writeback() {
    for mode in [CacheMode::WriteThrough, CacheMode::Writeback] {
        session(mode, |a| {
            let (attr, fh) = a.create_file(1, OsStr::new("x"), libc::O_WRONLY).unwrap();
            a.write_file(attr.ino.0, fh, 0, b"abc", false).unwrap();
            let read = read(a, attr.ino.0, fh, 0, 3);
            if mode == CacheMode::Writeback {
                assert_eq!(read.unwrap(), b"abc");
            } else {
                assert_eq!(read, Err(libc::EBADF));
            }
        });
    }
}

#[test]
fn handle_exhaustion_cannot_publish_a_new_name() {
    session(CacheMode::WriteThrough, |a| {
        for _ in 0..OPEN_LIMIT {
            a.open_directory(1).unwrap();
        }
        assert_eq!(
            a.create_file(1, OsStr::new("no"), libc::O_RDWR),
            Err(libc::EMFILE)
        );
        assert!(a.fs.lookup(InodeId::ROOT, b"no").is_err());
    });
}

#[test]
fn only_kernel_delayed_writes_may_use_the_target_inode_pin() {
    for mode in [CacheMode::WriteThrough, CacheMode::Writeback] {
        session(mode, |a| {
            let (target, fh) = a
                .create_file(1, OsStr::new("target"), libc::O_RDWR)
                .unwrap();
            let (other, guessed) = a.create_file(1, OsStr::new("other"), libc::O_RDWR).unwrap();
            let ino = target.ino.0;
            a.write_file(ino, fh, 0, b"abc", false).unwrap();
            a.release_file(ino, fh).unwrap();
            assert_eq!(a.write_file(ino, guessed, 0, b"?", false), Err(libc::EBADF));
            assert_eq!(a.write_file(ino, fh, 0, b"?", false), Err(libc::EBADF));
            assert_eq!(a.write_file(ino, guessed, 1, b"!", true), Ok(1));
            assert_eq!(a.write_file(ino, 0, 2, b"z", true), Ok(1));
            assert_eq!(a.attr(other.ino.0).unwrap().size, 0);
            let reader = a.open_file(ino, libc::O_RDONLY).unwrap();
            assert_eq!(read(a, ino, reader, 0, 3).unwrap(), b"a!z");
            assert_eq!(a.write_file(ino, reader, 0, b"?", false), Err(libc::EBADF));
            a.forget_refs(ino, 1);
            assert_eq!(a.write_file(ino, guessed, 0, b"?", true), Err(libc::ESTALE));
            assert_eq!(read(a, ino, reader, 0, 3).unwrap(), b"a!z");
        });
    }
}

#[test]
fn create_needs_room_for_both_the_open_and_its_lookup_pin() {
    session(CacheMode::WriteThrough, |a| {
        // Deliberately exhaust the core table independently of the adapter's
        // user-open limit. Leave room for one open, but no second pin.
        let existing =
            a.fs.create(InodeId::ROOT, b"existing", Access::Read)
                .unwrap();
        let node = a.fs.stat(existing).unwrap().id;
        let mut handles = vec![existing];
        loop {
            match a.fs.open_inode(node, Access::Read) {
                Ok(handle) => handles.push(handle),
                Err(Error::HandlesFull) => break,
                Err(error) => panic!("{error:?}"),
            }
        }
        let before = a.fs.state();
        assert_eq!(
            a.link_file(InodeId::ROOT, OsStr::new("no-link"), node),
            Err(libc::EMFILE)
        );
        assert_eq!(a.fs.state(), before);
        assert_eq!(a.fs.stat(existing).unwrap().links, 1);
        a.fs.close(handles.pop().unwrap()).unwrap();
        assert_eq!(
            a.create_file(1, OsStr::new("no"), libc::O_RDWR),
            Err(libc::EMFILE)
        );
        assert_eq!(a.fs.state(), before);
        assert_eq!(
            a.fs.lookup(InodeId::ROOT, b"no").map_err(errno),
            Err(libc::ENOENT)
        );
        assert!(a.opens.is_empty() && a.lookups.is_empty());
        a.fs.close(handles.pop().unwrap()).unwrap();
        let (attr, fh) = a.create_file(1, OsStr::new("yes"), libc::O_RDWR).unwrap();
        a.release_file(attr.ino.0, fh).unwrap();
        a.forget_refs(attr.ino.0, 1);
        for handle in handles {
            a.fs.close(handle).unwrap();
        }
    });
}

#[test]
fn exhausted_lookup_counter_rejects_link_before_commit() {
    session(CacheMode::Writeback, |a| {
        let (attr, fh) = a.create_file(1, OsStr::new("x"), libc::O_RDWR).unwrap();
        let ino = attr.ino.0;
        a.lookups.get_mut(&ino).unwrap().count = u64::MAX;
        let before = a.fs.state();
        assert_eq!(
            a.link_file(InodeId::ROOT, OsStr::new("no"), id(ino).unwrap()),
            Err(libc::EOVERFLOW)
        );
        assert_eq!(a.fs.state(), before);
        assert_eq!(a.attr(ino).unwrap().nlink, 1);
        assert_eq!(a.lookups[&ino].count, u64::MAX);
        a.forget_refs(ino, u64::MAX);
        let linked = a
            .link_file(InodeId::ROOT, OsStr::new("yes"), id(ino).unwrap())
            .unwrap();
        assert_eq!(linked.nlink, 2);
        assert_eq!(a.lookups[&ino].count, 1);
        a.release_file(ino, fh).unwrap();
        a.forget_refs(ino, 1);
    });
}

#[test]
fn reused_reply_buffer_exposes_only_the_initialized_prefix() {
    session(CacheMode::WriteThrough, |a| {
        let (attr, fh) = a.create_file(1, OsStr::new("short"), libc::O_RDWR).unwrap();
        let ino = attr.ino.0;
        a.write_file(ino, fh, 2, b"abc", false).unwrap();
        let mut buffers = readers::Buffers {
            scratch: [0xff; BLOCK_SIZE],
            data: vec![0xff; BLOCK_SIZE],
        };
        let request = readers::Read {
            ino,
            fh,
            size: BLOCK_SIZE as u32,
            offset: 0,
        };
        assert_eq!(a.read_file(request, &mut buffers).unwrap(), b"\0\0abc");
        assert_eq!(
            a.read_file(
                readers::Read {
                    offset: 5,
                    ..request
                },
                &mut buffers
            )
            .unwrap(),
            b""
        );
        assert_eq!(
            a.read_file(
                readers::Read {
                    size: u32::MAX,
                    ..request
                },
                &mut buffers
            ),
            Err(libc::EINVAL)
        );
        a.release_file(ino, fh).unwrap();
        assert_eq!(a.read_file(request, &mut buffers), Err(libc::EBADF));
        a.forget_refs(ino, 1);
    });
}
