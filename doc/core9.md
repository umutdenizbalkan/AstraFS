# AFS-CORE9 incremental catalog

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

## Publication contract

Version 3 is opt-in for fresh images. The [version 2 layout](core8.md)
still defines the fixed homes, record stream, page body and checksum rules.
Keep the compact and full-snapshot writers for existing images. There is
no automatic conversion.

Let S be the journal sequence, G the generation of the selected root and
P the generation of a page named by that root. After initialization,
**0 < P ≤ G ≤ S**. Every publication advances S by one. An update to
persistent metadata sets G to the new S. Only changed or newly active
pages take that S. A data-only commit preserves G and the root checksum
exactly. The next metadata change can therefore skip generation numbers.
Sequence zero has no filesystem. Never wrap a sequence.

The commit flush publishes the whole transaction. A pending commit
selects its own root image if G equals S, otherwise the installed root.
Read each active page with P equal to S from the log and every other
page from its fixed home. Require exactly this set of changed pages.
Inherited pages must be no newer than the prior root. Validate the complete
result and all logged data before the recovery fence or any installation.
A clean checkpoint selects homes alone. The same rules apply after an
interrupted replay. Keep the four flushes and the reopen fence from
[the journal protocol](journal.md#ordering-and-failures).

## Use and compatibility

Run in a private test directory against a new, disposable image.

```sh
cargo build --locked -p astrafs-linux
target/debug/astrafs format delta.afs 128 --incremental
target/debug/astrafs inspect delta.afs
```

Use [the Linux mount procedure](linux.md) for either cache mode. The
formatter defaults to version 1. The separate `--paged` flag selects
version 2. Older readers reject version 3 at journal open. The v0 headers
remain unchanged. Inspection reports the validated `metadata_generation`
alongside the journal sequence, including pending transactions. For versions
1 and 2 the two values always match.

## On-disk changes from version 2

All integers are little-endian. A binding is a u64 generation followed by
the u32 CRC32C of root bytes 0–4091. The commit descriptor and checkpoint
use the following fields. The unchanged control checksum covers all of them.

| Bytes inclusive | Meaning |
| --- | --- |
| 8–9 | Control version 3 |
| 12–13 | Capacity C, 6 through 246 |
| 56–63 | Journal sequence S |
| 64–4063 | Commit entries followed by zero padding, all zero in a checkpoint |
| 4064–4075 | Selected root binding |
| 4076–4087 | Root binding immediately before this transaction |
| 4088 | Bit i set exactly when page i was published at S |
| 4089–4090 | Zero |
| 4091–4095 | Existing control CRC32C and closing tag |

Sequence zero requires zero bindings and mask. The first publication uses
a zero prior binding. Equal complete controls must agree on both bindings
and mask. A pending successor must name the complete checkpoint's selected
binding as its prior binding. If a control is torn, only its intact sibling
supplies the bindings. The [control decoder](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/record.rs)
also checks entry types, uniqueness, homes and reserved bytes.

An update lists up to C − 5 data blocks, then exactly the marked pages in
ascending index order, then a root if G equals S. Every commit at S > 0 must
contain at least one entry. A data-only commit has a zero mask and identical
bindings. Metadata entries still cover bytes 0–4091, data entries the entire
block. The decoder checks the root entry against the selected binding.

The root magic is `AFSROOT3`. Bytes 8–15 hold G. Each reference starting
at byte 128 now takes 24 bytes, with the same home, checksum and four
zero bytes as before, followed by P as a u64. Pages use `AFSPAGE3` and
store P at bytes 8–15. Unused references and page padding are zero.
The [reader](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/pages.rs) checks every referenced
generation, home, volume, index, used length and embedded checksum.
Never substitute an already installed page for a missing log entry.

## Write path and bounds

- [File operations](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs.rs) read the live bank until the first
  metadata modification. Overwrites inside visible mappings skip copying
  the bank and encoding the catalog. Filling a hole or revealing a hidden
  tail can change metadata even when the file length stays constant.
- Metadata edits serialize a private restart view. The [encoder](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/pages.rs)
  compares the exact page contents and length against cached active pages.
  Only the candidate generation and checksum are excluded. Comparing
  checksums alone could miss changes. A shrinking root drops unused tail
  references. Growth always writes reactivated pages in full. Update the
  cache only after successful checkpointing or validated recovery.
- A pinned, unlinked inode has no persistent name or allocation. Changes
  confined to its in-memory state can leave an empty write set. Swap the
  live bank without consuming a sequence in that case. Writes of actual
  file data still use the journal.
- `FileSystem::format_incremental` reserves five of W caller buffers for
  the installed catalog (20 KiB), then sets C = W − 5. The image array
  limit remains 251 blocks. Formatting needs at least 11. File sessions
  require W ≥ 10 and can touch at most min(W − 5, C) − 5 data blocks per
  write. Recovery and inspection need five cache buffers plus one block
  per pending entry. The redo budget counts only actual entries.
- The Linux formatter uses 43 buffers for 38 log slots. As in version 2,
  the image needs at least 48 blocks. The root is at 42, pages at 43–46
  and data starts at 47. A misaligned 128 KiB request still fits.

## Verification

The [simulator tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/incremental.rs)
compare independent bytes and count full 4096-byte writes on a four-page
catalog. Counts include payloads, controls and home writes. Each operation
still uses four transaction flushes plus one fence on first mutation after
reopen. The trace excludes filesystem creation and test setup.

| Operation | Catalog blocks staged | Total block writes |
| --- | --- | ---: |
| Version 2 overwrite of one full data block | All four pages and root | 14 |
| Version 3 overwrite of the same block | None | 4 |
| Version 3 append of one full data block | Pages 0 and 3 and root | 10 |
| Version 3 same-length rename within one page | Page 1 and root | 6 |

The overwrite and append traces have 19 and 25 device calls including open.
Their replay traces have 17 and 20. The suite injects I/O failure and power
loss before and after each call, plus 12 prefix lengths on every write.
These 576 schedules check inspection and two reopens from durable bytes.
Six additional sector mixtures cover interrupted flushes, including
repeated loss during replay. Live reopen tests keep a volatile commit or
checkpoint visible after an I/O error, then interrupt installation or log
reuse. A retry test alternates long and short torn descriptors before a
data-only commit. Separate tests check generation exhaustion, resealed
inconsistencies, cache reuse and rejection before the first fence.

Run the focused simulator suite from the repository root.

```sh
cargo test --locked -p astrafs-simulator --test paged incremental
```

The [Linux image test](../platform/linux/tests/images.rs) checks the CLI and
33-block request. [Mount tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs) cover
both cache modes, including [ambiguous backing syncs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs).
The [publication property](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/fuzz/fuzz_targets/publication.rs) compares
overwrites and extensions with a byte vector on either side of the commit
flush. Run the [HARDEN3 commands](harden3.md#evidence) with `paged` and
`publication` added to the target list.

These are logical block counts under the [simulator model](v0.md#limits).
They cannot predict hardware latency, device write amplification or survival
of physical power loss. The four-page ceiling and single-writer restriction
remain. A packed insertion can shift all subsequent pages. [CONC1](conc1.md)
defines reader lifetimes in a single group. Dynamic metadata allocation
and migration remain open.
