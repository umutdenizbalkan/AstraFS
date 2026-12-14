# AstraFS contributor and AI agent rules

## Canonical source header

Start every new AstraFS source file with these exact two lines. Keep them in
all existing source files, including Rust modules, examples and tests.

```rust
// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan
```

- Put the first slash at byte zero. No byte order mark, whitespace, module
  documentation, attributes or other content may precede the header.
- Preserve the spelling, order, year and copyright holder. Do not omit the
  header or add other license text to source files.
- Make contributions available under both license alternatives. Do not
  import code whose terms or required notices conflict with this rule.
- Keep the workspace license in the root Cargo manifest. Every member
  must declare `license.workspace = true`.

Linux CI checks the first two lines of every tracked Rust file, including
files outside the current crate directories.

## Documentation

Keep all project documentation in `doc/`. Use [the project guide](README.md)
as the index. Keep the full license texts in [LICENSE-GPL](LICENSE-GPL) and
[LICENSE-APACHE](LICENSE-APACHE). Do not create a parallel `docs/` directory.

The root `AGENTS.md` and `README.md` are symbolic links to this file and
the project guide. Edit the files in `doc/` directly.

## Work checklist

Read [the work checklist](TODO.md) before starting a milestone. Update it in
the same change that implements a tracked item. Mark verified work complete
and link its implementation, tests or documentation. Split partial deliveries
so unfinished work stays unchecked. Record newly deferred work and keep the
project guide consistent. Preserve completed entries for review. State
what each milestone verifies and name significant exclusions. Review
[production readiness](production-readiness.md) separately when a change
affects a release gate. Link evidence for any gate marked complete.

## Rust and platform boundaries

Review any new dependency in the portable core and preserve the crate-level
unsafe bans in production code. The [Linux boundary audit](harden4.md) identifies
the five test-only mapping operations. Review new FFI, lint exceptions,
changes to the audited dependencies and buffer or reply lifetime changes
in the same PR. Update the audit, tests and [CI check](../.github/workflows/linux.yml)
together. Recheck these assumptions before allowing untrusted images or
starting kernel integration.
