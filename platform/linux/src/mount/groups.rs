// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One daemon, one locked backing file and a distinct FUSE superblock
//! per group. The kernel rejects cross-mount link and rename with EXDEV.

use super::{CacheMode, Workspace, mountpoint, older_format, reopen_error, serve};
use crate::{GroupVolume, ReadOnlyImage};
use astrafs_core::group::MAX_GROUPS;
use std::{io, os::unix::fs::MetadataExt, path::Path, sync::mpsc, thread};

/// Serve independent group roots until each has been unmounted. Selected
/// journals can replay before attachment. Startup failure drops all staged
/// mounts, but cannot undo replay. Use only private, stable mount paths.
pub fn mount_groups(path: &Path, roots: &[(u32, &Path)], cache: CacheMode) -> io::Result<()> {
    if !(2..=MAX_GROUPS as usize).contains(&roots.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected 2–64 group roots",
        ));
    }
    let mut roots = roots.to_vec();
    roots.sort_unstable_by_key(|&(id, _)| id);
    let mut dirs = Vec::with_capacity(roots.len());
    let mut seen = Vec::with_capacity(roots.len());
    for &(_, dir) in &roots {
        let dir = mountpoint(path, dir)?;
        let meta = dir.metadata()?;
        let key = (meta.dev(), meta.ino());
        if seen.contains(&key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate mountpoint",
            ));
        }
        seen.push(key);
        dirs.push(dir);
    }

    older_format(&mut ReadOnlyImage::open(path)?)?;
    let volume = GroupVolume::open(path)?;
    let ids: Vec<_> = roots.iter().map(|&(id, _)| id).collect();
    let mut writers = volume.try_claim(&ids)?;
    let mut work: Vec<_> = ids.iter().map(|_| Workspace::default()).collect();
    let mut sessions = Vec::with_capacity(ids.len());
    for (writer, bank) in writers.iter_mut().zip(&mut work) {
        let id = writer.group().id();
        let fs = writer.reopen(bank).map_err(|e| reopen_error(e, Some(id)))?;
        sessions.push((id, fs));
    }

    // Do not dispatch requests until every handshake succeeded. A failed
    // spawn or handshake drops all start senders before the scope joins.
    thread::scope(|scope| {
        let mut starts = Vec::new();
        let mut workers = Vec::new();
        for ((id, fs), dir) in sessions.into_iter().zip(dirs) {
            let (ready, wait) = mpsc::sync_channel(0);
            let (start, gate) = mpsc::channel();
            let worker = thread::Builder::new()
                .name(format!("astrafs-group-{id}"))
                .spawn_scoped(scope, move || {
                    serve(fs, cache, move |server, config| {
                        let session = fuser::Session::new(server, dir, config)?;
                        if ready.send(()).is_ok() && gate.recv().is_ok() {
                            session.run()?;
                        }
                        Ok(())
                    })
                    .map_err(|e| io::Error::new(e.kind(), format!("group {id}: {e}")))
                })?;
            if wait.recv().is_err() {
                return worker
                    .join()
                    .map_err(|_| io::Error::other("group startup panicked"))?;
            }
            starts.push(start);
            workers.push(worker);
        }
        for start in starts {
            let _ = start.send(());
        }
        // A normal unmount of one root leaves its peers usable. Drain all
        // workers and keep the shared file locked until the last one exits.
        let mut failures = Vec::new();
        for worker in workers {
            let outcome = worker
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("group worker panicked")));
            if let Err(err) = outcome {
                failures.push(err.to_string());
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(failures.join("\n")))
        }
    })
}
