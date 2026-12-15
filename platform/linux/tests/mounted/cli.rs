// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Compare both front ends on identical starting bytes and the same operations.
use super::*;

const NEW: &str = env!("CARGO_BIN_EXE_astrafs");
const OLD: &str = env!("CARGO_BIN_EXE_astrafs-linux");

#[test]
#[ignore = "requires /dev/fuse"]
fn both_commands_mount_write_and_reopen_the_same_roots() {
    for (grouped, pair) in [(false, false), (true, false), (true, true)] {
        let tmp = tempdir().unwrap();
        let seed = tmp.path().join("seed");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        if grouped {
            astrafs_linux::format_grouped(&seed, 256, [1; 16], 2).unwrap();
        } else {
            astrafs_linux::format_incremental(&seed, 256, [1; 16]).unwrap();
        }
        let mut previous = None;
        for bin in [OLD, NEW] {
            let image = tmp.path().join(if bin == NEW { "new" } else { "old" });
            fs::copy(&seed, &image).unwrap();
            let mut cmd = Command::new(bin);
            cmd.stderr(Stdio::piped());
            if pair {
                if bin == NEW {
                    cmd.arg("mount").arg(&image).arg("--groups");
                } else {
                    cmd.arg("mount-groups").arg(&image);
                }
                cmd.arg("2").arg(&b).arg("1").arg(&a);
            } else {
                cmd.arg("mount").arg(&image).arg(&a);
                if grouped {
                    cmd.args(["--group", "2"]);
                }
            }
            let daemon = Mounted::launch(cmd, &a, pair.then_some(b.as_path()), grouped && !pair);
            for (exe, op) in [(OLD, "fsck"), (NEW, "check"), (NEW, "repair")] {
                let mut check = Command::new(exe);
                check.arg(op).arg(&image);
                if op == "repair" {
                    check.args(["--header", "--apply"]);
                }
                assert_eq!(check.output().unwrap().status.code(), Some(32));
            }
            for (root, data) in [(&a, b"one"), (&b, b"two")]
                .into_iter()
                .take(1 + usize::from(pair))
            {
                let mut f = File::create(root.join("data")).unwrap();
                f.write_all(data).unwrap();
                f.sync_all().unwrap();
            }
            daemon.finish();
            let reports = astrafs_linux::fsck_volume(&image).unwrap();
            assert_eq!(reports.len(), 1 + usize::from(grouped));
            assert_eq!(reports[0].accounting.files, usize::from(!grouped || pair));
            if grouped {
                assert_eq!(reports[1].accounting.files, 1);
            }
            let bytes = fs::read(&image).unwrap();
            if let Some(other) = previous.replace(bytes.clone()) {
                assert!(bytes == other, "mounted bytes differed across CLI names");
            }
            let remount = if pair {
                Mounted::pair(&image, &a, &b, false)
            } else {
                Mounted::start_selected(&image, &a, false, grouped.then_some(2))
            };
            assert_eq!(fs::read(a.join("data")).unwrap(), b"one");
            if pair {
                assert_eq!(fs::read(b.join("data")).unwrap(), b"two");
            }
            remount.finish();
        }
    }
}
