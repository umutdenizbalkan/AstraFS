// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Opt-in dense stream through the Linux image adapter. Keep storage and
//! time costs explicit. The expected bytes are generated a chunk at a time.
use astrafs_core::{BLOCK_SIZE, InodeId, fs::Access};
use astrafs_linux::{Image, Workspace, format_incremental, fsck_volume};

fn fill(bytes: &mut [u8], offset: u64) {
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        let position = offset + (i as u64) * 8;
        let word = position.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(23);
        chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
    }
}

#[test]
#[ignore = "requires ASTRAFS_STREAM_BYTES and matching free space for a disposable regular image"]
fn dense_stream_survives_offline_check_and_reopen() {
    let size: u64 = std::env::var("ASTRAFS_STREAM_BYTES")
        .expect("choose a stream size in bytes")
        .parse()
        .unwrap();
    assert!(size > 0 && size < i64::MAX as u64);
    let blocks = size.div_ceil(BLOCK_SIZE as u64);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("stream.afs");
    format_incremental(&path, blocks + 64, [0x72; 16]).unwrap();
    let mut expected = vec![0; 128 * 1024];
    let mut actual = vec![0; expected.len()];
    for writing in [true, false] {
        let mut work = Workspace::default();
        let mut image = Image::open(&path).unwrap();
        let mut fs = work.reopen(&mut image).unwrap();
        let handle = if writing {
            fs.create(InodeId::ROOT, b"stream", Access::Write)
        } else {
            fs.open(InodeId::ROOT, b"stream", Access::Read)
        }
        .unwrap();
        let mut offset = 0;
        while offset < size {
            let n = (size - offset).min(expected.len() as u64) as usize;
            fill(&mut expected[..n], offset);
            if writing {
                assert_eq!(fs.write_at(handle, offset, &expected[..n]).unwrap(), n);
            } else {
                assert_eq!(fs.read_at(handle, offset, &mut actual[..n]).unwrap(), n);
                assert!(actual[..n] == expected[..n], "data mismatch at {offset}");
            }
            offset += n as u64;
        }
        if writing {
            fs.fsync(handle).unwrap();
        } else {
            assert_eq!(fs.read_at(handle, size, &mut actual[..1]).unwrap(), 0);
        }
        fs.close(handle).unwrap();
        drop(image);
        let result = fsck_volume(&path).unwrap();
        assert_eq!(result[0].accounting.allocated_blocks, blocks);
        eprintln!(
            "{} {size} bytes in {blocks} blocks",
            if writing { "wrote" } else { "verified" }
        );
    }
}
