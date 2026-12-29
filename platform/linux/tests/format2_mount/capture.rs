// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a process says on standard error, kept from its start. The server writes a warning
//! before it answers the request that failed. A test that waits for that answer cannot empty
//! a pipe at the same time, and with a full one both would wait for ever.

use std::{
    fs::File,
    io,
    os::unix::fs::FileExt,
    process::{Child, Command, Stdio},
};

/// A temporary file without a name, in no mount and no image of a test. It takes every byte
/// at once, and is gone with its last user, however the process ends.
pub struct Capture(File);

impl Capture {
    /// Start `command` with its standard error in a new file.
    pub fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        let file = tempfile::tempfile()?;
        let child = command.stderr(Stdio::from(file.try_clone()?)).spawn()?;
        Ok((child, Self(file)))
    }

    /// Everything until now, and all of it once the process has ended. This leaves the
    /// position alone, which the process shares.
    pub fn text(&self) -> String {
        let mut bytes = vec![0; self.0.metadata().unwrap().len() as usize];
        self.0.read_exact_at(&mut bytes, 0).unwrap();
        String::from_utf8(bytes).unwrap()
    }
}

mod tests {
    use super::Capture;
    use crate::{Mounted, unmount};
    use std::{
        io::{self, Read},
        path::Path,
        process::{Child, Command, Stdio},
        sync::mpsc,
        thread,
        time::Duration,
    };
    use tempfile::tempdir;

    /// More than the largest pipe that a user gets by default, 1 MiB.
    const LINES: usize = 12_000;

    /// Says all lines, then tells that on standard output, and waits for the end of its
    /// input. So the signal comes from a process that is still there.
    fn talker() -> Command {
        let mut command = Command::new("sh");
        let script = "i=0; while [ $i -lt $0 ]; do i=$((i + 1)); echo \"astrafs: warning: \
            group 1: the contents of inode 2, file block $i, block 600 do not match their \
            digest. Requests that need the block fail\" >&2; done; echo said; read -r _; exit 7";
        command.args(["-c", script, &LINES.to_string()]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        command
    }

    fn lines() -> String {
        let line = |i| {
            format!(
                "astrafs: warning: group 1: the contents of inode 2, file block {i}, block 600 \
                 do not match their digest. Requests that need the block fail\n"
            )
        };
        (1..=LINES).map(line).collect()
    }

    /// Ends with the test, also with a failed one.
    struct Guard(Child);

    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Whether the signal arrives in time.
    fn signals(child: &mut Child, limit: Duration) -> bool {
        let mut out = child.stdout.take().unwrap();
        let (send, arrived) = mpsc::channel();
        // It ends with the process, at the latest.
        thread::spawn(move || {
            let mut text = [0; 5];
            let _ = send.send(out.read_exact(&mut text).is_ok_and(|()| text == *b"said\n"));
        });
        arrived.recv_timeout(limit) == Ok(true)
    }

    /// The process gets all of it out while nobody reads, and nothing is lost.
    #[test]
    fn a_full_log_does_not_stop_the_server() {
        let expected = lines();
        assert!(expected.len() > 1 << 20);
        let (child, said) = Capture::spawn(&mut talker()).unwrap();
        let mut child = Guard(child);
        assert!(signals(&mut child.0, Duration::from_secs(60)));
        assert!(said.text() == expected);
        assert!(child.0.try_wait().unwrap().is_none());
        drop(child.0.stdin.take());
        assert_eq!(child.0.wait().unwrap().code(), Some(7));
        assert!(said.text() == expected);
    }

    /// The control: with a pipe that is read at the end, the same process never gets there.
    #[test]
    fn a_pipe_that_is_read_at_the_end_stops_it() {
        let mut child = Guard(talker().stderr(Stdio::piped()).spawn().unwrap());
        let mut pipe = child.0.stderr.take().unwrap();
        assert!(!signals(&mut child.0, Duration::from_secs(1)));
        assert!(child.0.try_wait().unwrap().is_none());
        // Room again, and it goes on.
        drop(child.0.stdin.take());
        let mut text = String::new();
        pipe.read_to_string(&mut text).unwrap();
        assert_eq!(child.0.wait().unwrap().code(), Some(7));
        assert!(text == lines());
    }

    /// What a process said is there after a kill, too.
    #[test]
    fn a_kill_keeps_the_log() {
        let (child, said) = Capture::spawn(&mut talker()).unwrap();
        let mut child = Guard(child);
        assert!(signals(&mut child.0, Duration::from_secs(60)));
        drop(child);
        assert!(said.text() == lines());
    }

    /// A server that ends before its mount is there, with its reason in the panic.
    #[test]
    fn an_early_end_shows_the_log() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_owned();
        let failed = thread::spawn(move || {
            Mounted::start(Path::new("/nowhere/image"), &root, &[]);
        });
        let panic = failed.join().unwrap_err();
        let text = panic.downcast_ref::<String>().unwrap();
        let start = "the mount ended: exit status: ";
        let (_, log) = text.split_once(start).expect(text);
        assert!(
            log.contains("No such file") || log.contains("NotFound"),
            "{text}"
        );
    }

    fn is_running(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    /// A drop ends the server and its mount. So does a failed unmount: the server is not
    /// left behind.
    #[test]
    #[ignore = "requires FUSE"]
    fn a_drop_leaves_no_server() -> io::Result<()> {
        let dir = tempdir()?;
        let (image, root) = (dir.path().join("image"), dir.path().join("root"));
        std::fs::create_dir(&root)?;
        crate::format(&image, 1_500, &[]);
        let device = |path: &Path| std::os::unix::fs::MetadataExt::dev(&path.metadata().unwrap());
        for unmounted in [false, true] {
            let mounted = Mounted::start(&image, &root, &[]);
            let pid = mounted.server.id();
            assert_ne!(device(&root), device(dir.path()));
            if unmounted {
                // Somebody else was first, so the harness fails here.
                unmount(&root);
                let result = thread::spawn(move || mounted.stop()).join();
                assert!(result.is_err());
            } else {
                drop(mounted);
            }
            assert!(!is_running(pid));
            assert_eq!(device(&root), device(dir.path()));
        }
        Ok(())
    }
}
