# AstraFS

AstraFS is an independent Rust filesystem engine. Linux is the first OS target.
A future YARM userspace server should be able to reuse the same core.

**AFS-CORE3 adds a high-fanout B+ tree and free-space lookup indexes.**
AstraFS can format and probe a simulated volume, manage aligned block
ranges and query ordered metadata. Allocation and tree state are volatile.
The v0 header format is experimental. There is no mount path, file API or
real-device backend.

See the [work checklist](TODO.md) for completed milestones and remaining work.

## Licensing and contributions

AstraFS is dual-licensed under `GPL-2.0-only OR Apache-2.0`. Recipients may
choose either [GNU GPL version 2 only](LICENSE-GPL) or
[Apache License 2.0](LICENSE-APACHE). Contributions must be available under
both alternatives so that recipients retain this choice.

Read the [source header and documentation rules](AI_AGENT_RULES.md) before
contributing.

## Start here

Run the tree, allocator and crash suites with stable Rust from the workspace
root. No external crates or devices are needed.

```sh
cargo test -p astrafs-core --lib --test btree --test allocator --test allocator_model
cargo test -p astrafs-simulator --test allocator --test crash
```

- [Core](../core/src/lib.rs) provides a fixed-block I/O contract, checked geometry,
  CRC32C, a canonical header codec, guarded format and read-only probe. Header
  operations reuse one caller-supplied 4 KiB scratch buffer. The core forbids
  unsafe Rust and requires neither heap allocation nor an OS.
- [Free-space management](allocator.md) covers the usable range, caller-owned
  storage, alignment, exact reservations and release semantics.
- [B+ trees](btree.md) support ordered metadata, range scans and read-only
  lookup of free runs by address or size.
- [Simulator](../platform/simulator/src/lib.rs) separates pending writes from durable
  bytes. Its operation trace and explicit fault positions make failures reproducible.
  This synchronous test interface leaves future Linux I/O scheduling open.
- [Volume format and crash model](v0.md) specifies the byte layout,
  selection rules, durability assumptions and expected failure outcomes.

## Verification

[Linux CI](../.github/workflows/linux.yml) checks the Rust source headers and the
license declared by each workspace package. It tests the allocator and tree
examples, including the stale-view compile failure. It also runs these checks
on pull requests and pushes to main.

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

Only the two crates above exist. Future work includes parallel storage groups
and a journal per group.

| Area | Working in CORE3 | Planned |
| --- | --- | --- |
| `core/` | device, checksum, header, volume, allocator, extent, btree | directory, inode, journal, transaction, snapshot, recovery |
| `platform/` | simulator | linux, yarm |
| `tools/` | — | mkfs, fsck, inspect, benchmark |
| `tests/` | Tree, allocator, crash and corruption tests live in their owning crates | shared crash, concurrency and corruption suites |

The next planned milestone is AFS-CORE4, covering inodes, file extents and
directories. See the [work checklist](TODO.md) for outstanding storage and
recovery work.
