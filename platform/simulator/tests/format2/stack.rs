// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! How much stack some operations take. A child process runs them on a thread that
//! has part of its stack taken. An overflow ends the child, which the parent sees.

const BALLAST: &str = "ASTRAFS_TEST_BALLAST";
/// Start the thread and do nothing, to know what the thread itself takes.
const IDLE: &str = "ASTRAFS_TEST_BALLAST_IDLE";
const THREAD: usize = 512 * 1024;

/// Take at least `bytes` of the stack, then call `f`.
#[inline(never)]
fn sink(bytes: usize, f: &mut dyn FnMut()) {
    let page = std::hint::black_box([1u8; 16]);
    if bytes > 0 {
        let here = std::ptr::from_ref(&page).addr();
        sink_from(here, bytes, f);
    } else {
        f();
    }
    std::hint::black_box(&page);
}

/// Descend until the stack has grown by `bytes` since `top`.
#[inline(never)]
fn sink_from(top: usize, bytes: usize, f: &mut dyn FnMut()) {
    let page = std::hint::black_box([1u8; 16]);
    if top.abs_diff(std::ptr::from_ref(&page).addr()) < bytes {
        sink_from(top, bytes, f);
    } else {
        f();
    }
    std::hint::black_box(&page);
}

/// How finely the ballast is searched, in bytes. [`sink_from`] adds a frame of its own.
const STEP: usize = 16;

/// The most ballast, in bytes, with which the test `child` still succeeds on a stack of
/// [`THREAD`] bytes.
fn most_ballast(child: &str, idle: bool) -> usize {
    let works = |size: usize| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", child, "--test-threads=1"]);
        command.env(BALLAST, size.to_string());
        if idle {
            command.env(IDLE, "1");
        }
        command.output().unwrap().status.success()
    };
    // A C library may round the requested size up, so start well above it.
    let (mut low, mut high) = (0, THREAD + 64 * 1024);
    assert!(works(low) && !works(high));
    while high - low > STEP {
        let middle = usize::midpoint(low, high);
        if works(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

/// What the operations of the test `child` take, in bytes: the difference between the
/// ballast with and without them. The system takes a part of each stack that is not the
/// same everywhere. Two values in whole KiB would give a difference that depends on it.
pub fn measure(child: &str) -> usize {
    let used = most_ballast(child, true) - most_ballast(child, false);
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!("STACK,{child},{build},bytes={used}");
    used
}

/// Whether this process is a child of [`measure`].
pub fn is_child() -> bool {
    std::env::var(BALLAST).is_ok()
}

/// Whether this child leaves the operations out, and so has nothing to check.
#[allow(dead_code)]
pub fn is_idle() -> bool {
    std::env::var(IDLE).is_ok()
}

/// Run `act` on a thread with the ballast of this child.
pub fn on_thread(mut act: impl FnMut() + Send) {
    let size: usize = std::env::var(BALLAST).unwrap().parse().unwrap();
    let idle = std::env::var(IDLE).is_ok();
    let mut act = || {
        if !idle {
            act();
        }
    };
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new().stack_size(THREAD);
        let run = move || sink(size, &mut act);
        thread.spawn_scoped(scope, run).unwrap().join().unwrap();
    });
}

/// The ceilings of a release build, in bytes. They are what AFS-POSIX1 measured with Rust
/// 1.97 and 1.101 and less than 100 bytes more, because a result moves by up to 54 with the
/// size of the frames of [`sink_from`]. So any real growth fails. A new compiler can also
/// move them: then measure the old code with it before you change a value. A debug build
/// only has to stay below 128 KiB.
pub fn assert_within(used: usize, release: usize) {
    let ceiling = if cfg!(debug_assertions) {
        128 * 1024
    } else {
        release
    };
    assert!(
        used <= ceiling,
        "{used} bytes of stack, more than {ceiling}"
    );
}
