// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#![forbid(unsafe_code)]

use astrafs_core::journal::JournalState;
use astrafs_linux::{CacheMode, format, format_incremental, format_paged, inspect, mount};
use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "usage: astrafs-linux format IMAGE BLOCKS [--paged | --incremental]
       astrafs-linux inspect IMAGE
       astrafs-linux mount IMAGE EMPTY_DIRECTORY [--writeback]
unmount with fusermount3 -u DIRECTORY";

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
    match args.as_slice() {
        [cmd] if cmd == "--help" => println!("{USAGE}"),
        [cmd, path, count, options @ ..] if cmd == "format" => {
            let create = match options {
                [] => format,
                [flag] if flag == "--paged" => format_paged,
                [flag] if flag == "--incremental" => format_incremental,
                _ => return Err(usage()),
            };
            let blocks = count
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(usage)?;
            let mut id = [0; 16];
            File::open("/dev/urandom")?.read_exact(&mut id)?;
            create(Path::new(path), blocks, id)?;
            println!("Created {blocks} blocks");
        }
        [cmd, path] if cmd == "inspect" => {
            let report = inspect(Path::new(path))?;
            let header = report.volume.header;
            print!("volume=");
            for b in header.volume_id {
                print!("{b:02x}");
            }
            println!(
                " blocks={} headers={:?}",
                header.geometry.blocks(),
                report.volume.redundancy
            );
            println!(
                "catalog={:?} metadata={:?}",
                report.layout.catalog_format(),
                report.layout.metadata_range()
            );
            println!("metadata_generation={}", report.metadata_generation);
            match report.state {
                JournalState::Clean { sequence } => println!("clean sequence={sequence}"),
                JournalState::Committed { sequence, count } => {
                    println!("recovery required sequence={sequence} images={count}")
                }
                JournalState::ReopenRequired { .. } => {
                    return Err(io::Error::other("inspection interrupted"));
                }
            }
            println!(
                "inodes={} free_blocks={}",
                report.inodes, report.free_blocks
            );
        }
        [cmd, path, dir, options @ ..] if cmd == "mount" => {
            let mode = match options {
                [] => CacheMode::WriteThrough,
                [flag] if flag == "--writeback" => CacheMode::Writeback,
                _ => return Err(usage()),
            };
            mount(Path::new(path), Path::new(dir), mode)?;
        }
        _ => return Err(usage()),
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("astrafs-linux: {e}");
            ExitCode::FAILURE
        }
    }
}
