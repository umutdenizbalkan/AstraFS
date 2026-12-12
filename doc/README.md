# AstraFS

AstraFS is an independent Rust filesystem engine. Linux is the first OS target.
A future YARM userspace server should be able to reuse the same core.

**AFS-CORE1 is an experiment in durable volume identification.** It can format
a fresh memory image, lose power, reopen from durable bytes and inspect the two
superblocks. It cannot mount a filesystem or store files. The v0 format can
change. There is no real-device backend.

## Licensing and contributions

AstraFS is dual-licensed under `GPL-2.0-only OR Apache-2.0`. Recipients may
choose either [GNU GPL version 2 only](LICENSE-GPL) or
[Apache License 2.0](LICENSE-APACHE). Contributions must be available under
both alternatives so that recipients retain this choice.

Read the [source header and documentation rules](AI_AGENT_RULES.md) before
contributing.

## Start here

Run the crash suite with stable Rust from the workspace root. No external
crates or devices are needed.

```sh
cargo test -p astrafs-simulator --test crash
```

- [Core](../core/src/lib.rs) provides a fixed-block I/O contract, checked geometry,
  CRC32C, a canonical header codec, guarded format and read-only probe. It uses
  one caller-supplied 4 KiB scratch buffer and requires neither an allocator nor
  an OS. It forbids unsafe Rust.
- [Simulator](../platform/simulator/src/lib.rs) separates pending writes from durable
  bytes. Its operation trace and explicit fault positions make failures reproducible.
  This synchronous test interface leaves future Linux I/O scheduling open.
- [Volume format and crash model](v0.md) specifies the byte layout,
  selection rules, durability assumptions and expected failure outcomes.

## Verification

[Linux CI](../.github/workflows/linux.yml) checks the Rust source headers and the
license declared by each workspace package. It also runs these commands on
pull requests and pushes to main.

```sh
cargo fmt --all -- --check
cargo check -p astrafs-core --no-default-features
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

To build the portable library for a bare-metal target, install its Rust target
and run the following commands. CI also builds for `aarch64-unknown-none`
and `riscv64gc-unknown-none-elf`. These builds do not execute target code.

```sh
rustup target add x86_64-unknown-none
cargo build -p astrafs-core --no-default-features --target x86_64-unknown-none
```

## Project map

Only the two crates above exist. The roadmap leaves room for extent-based
allocation, parallel storage groups and a journal per group.

| Area | Working in CORE1 | Planned |
| --- | --- | --- |
| `core/` | device, checksum, header, volume | allocator, btree, directory, extent, inode, journal, transaction, snapshot, recovery |
| `platform/` | simulator | linux, yarm |
| `tools/` | — | mkfs, fsck, inspect, benchmark |
| `tests/` | Crash and corruption tests live in their owning crates | shared crash, concurrency and corruption suites |

The next design decision is how to describe the usable block range without
letting allocation overlap either superblock. No allocation metadata is frozen
in v0.
