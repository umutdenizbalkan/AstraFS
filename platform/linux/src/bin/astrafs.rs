// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    astrafs_linux::cli::Program::Astrafs.run()
}
