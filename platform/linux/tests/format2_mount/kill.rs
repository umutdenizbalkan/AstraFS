// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Kill the server at random points under load. The page cache of the host outlives
//! it, so this tests acknowledged work and the recovery, and not lost caches.
//! For those see `power`.

use crate::{
    DATA_CHECK, DIGESTS, Mounted, PLAIN, Rng, clean, format,
    model::{Session, Tree, difference, walk},
    seeds, sound,
};
use std::{fs, path::Path, thread, time::Duration};
use tempfile::tempdir;

/// After a crash the tree is that of the acknowledged steps, with or without the
/// step that was under way.
fn settle(session: &mut Session<'_>, root: &Path) {
    let (maybe, found) = (std::mem::take(&mut session.maybe), walk(root));
    let Some(first) = difference(&found, &session.tree.seen()) else {
        return;
    };
    let same = |tree: &Tree| difference(&found, &tree.seen()).is_none();
    match maybe.into_iter().find(same) {
        Some(tree) => session.tree = tree,
        None => panic!("neither before the last step nor after it: {first}"),
    }
}

fn kills(mode: &[&str], seed: u64) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 12_000, mode);
    let mut rng = Rng::new(seed);
    let homes: Vec<_> = (0..3).map(|i| root.join(format!("home{i}"))).collect();
    let mut sessions: Vec<_> = (0..)
        .zip(&homes)
        .map(|(i, home)| Session::new(home, seed * 10 + i))
        .collect();
    let mut steps = 0;
    for round in 0..8 {
        let options = [&[][..], &["--idle-checkpoint", "0.02"]][round % 2];
        let mounted = Mounted::start(&image, &root, options);
        for (home, session) in homes.iter().zip(&mut sessions) {
            if round == 0 {
                fs::create_dir(home).unwrap();
            }
            settle(session, home);
        }
        steps += thread::scope(|scope| {
            let work = |session| {
                scope.spawn(|| {
                    let session: &mut Session<'_> = session;
                    let mut steps = 0;
                    while session.step().is_ok() {
                        steps += 1;
                    }
                    // Without a server the names cannot be read, and the handles end.
                    session.handles.clear();
                    steps
                })
            };
            let workers: Vec<_> = sessions.iter_mut().map(work).collect();
            thread::sleep(Duration::from_millis(20 + rng.next() % 250));
            let join = || workers.into_iter().map(|w| w.join().unwrap()).sum::<u64>();
            mounted.kill_under(join)
        });
        sound(&image);
    }
    let mounted = Mounted::start(&image, &root, &[]);
    for (home, session) in homes.iter().zip(&mut sessions) {
        settle(session, home);
    }
    mounted.finish();
    assert_eq!(clean(&image).groups[0].orphans, 0);
    println!("KILL seed {seed}: 8 kills, {steps} acknowledged steps");
}

#[test]
#[ignore = "requires FUSE"]
fn kills_plain() {
    seeds(500, 3)
        .into_iter()
        .for_each(|seed| kills(PLAIN, seed));
}

#[test]
#[ignore = "requires FUSE"]
fn kills_digests() {
    seeds(600, 3)
        .into_iter()
        .for_each(|seed| kills(DIGESTS, seed));
}

#[test]
#[ignore = "requires FUSE"]
fn kills_data_check() {
    seeds(700, 3)
        .into_iter()
        .for_each(|seed| kills(DATA_CHECK, seed));
}
