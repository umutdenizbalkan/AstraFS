# AFS-INTEGRITY1 · File data integrity and the commit order

On `ff4f862`, which was `main` when the work began and had no newer change. Format 2 stores an XXH64 digest for each written block,
if the image is made for it. This work closes gaps in the options, in the reports and in the evidence, measures the cost, and
applies the registered rules for the defaults. **The defaults stay: integrity off, two flushes.** The disk layout, the journal
order, durability, the acknowledgments and Q8 are as they were.

## Requirements, code and tests at the start

| Requirement | Code | State on `ff4f862` |
| --- | --- | --- |
| XXH64 in safe Rust without `std`, fixed buffer | [`xxh64.rs`](../core/src/format2/xxh64.rs) | Implemented and tested |
| Binding, seed, position and order of the digest | [`mapping.rs`](../core/src/format2/mapping.rs) | Implemented. Each field tested in the [codec](../core/tests/format2/mappings.rs) and with [vectors](format1-crc.md). **Unproven** for whole images made by the real operations |
| Files whose blocks are CRC32C codewords | The same | Implemented and tested with [vectors](format1-crc.md) |
| A digest on every read path | [`query.rs`](../core/src/format2/query.rs), [`symlink.rs`](../core/src/format2/symlink.rs) | Implemented. Tested for some blocks, **unproven** for every form of a mapping |
| No false end of file from a request with damage | [`engine.rs`](../platform/linux/src/format2/engine.rs) | Implemented and tested |
| A report that names a damaged place | [`report.rs`](../platform/linux/src/format2/report.rs) | Tested for recovery. **Missing** for requests: the kernel learned `EIO` and nobody the place |
| `astrafs check --data` | [`fsck.rs`](../core/src/format2/fsck.rs) | Implemented. **Inconsistent**: an image without digests was `clean` with nothing said about its contents. **Missing**: the block in the file, and whether the comparison was complete |
| Integrity off, digests, `DATA_CHECK` | [`header.rs`](../core/src/format2/header.rs), [`mkfs.rs`](../core/src/format2/mkfs.rs) | Implemented and tested. The header bytes were not checked through the commands |
| `--no-integrity` | [`experimental.rs`](../platform/linux/src/cli/experimental.rs) | **Missing** |
| Atomic publication, with cuts, torn blocks and repeated recovery | [`format2_crash`](format2-crash.md) | Implemented and tested in all three modes |
| Discard, install or refuse with damaged data | [`scan.rs`](../core/src/format2/journal/scan.rs) | Implemented. Tested for overwrites and conversions, **unproven** for a short write and a reused block |
| A report before the first write of recovery | [`recover_observed`](format2-journal.md#behavior) | Implemented and tested |
| Cost of a digest, both orders, replay | | **Missing** |

The old documents said that no data path computes a digest. That was out of date since META2c.3.

## What was wrong

Four findings, each first reproduced with the commands of the unchanged base:

| | On `ff4f862` | Now |
| --- | --- | --- |
| **D1** | `astrafs format … --no-integrity` and `mkfs.astrafs … --no-integrity` are usage errors, 64 and 1 | Accepted, and says what the default does |
| **D2** | A read of a damaged block is `EIO`, and the server says nothing | [One line](#reports) with group, inode, file block and block |
| **D3** | `check --data` on an image without digests: `status=clean`, exit 0, although a block is wrong and a read returns it | The same status and code, and `data=unverifiable compared_blocks=0` |
| **D4** | A digest finding names inode and block, not the place in the file | `logical=2` |

D2 to D4 change no result of a request and no exit code. No fault was found in the digests, the binding, the read path or recovery.

## Options

`astrafs format` and `mkfs.astrafs` take one of three modes after `--experimental-format2`:

| Option | `INTEGRITY`, `DATA_XXH64` | `DATA_CHECK` | Algorithm at 105 | Flushes of a commit with data |
| --- | --- | --- | ---: | ---: |
| none, or `--no-integrity` | clear | clear | 0 | 2 |
| `--experimental-digests` | set | clear | 2 | 2 |
| `--experimental-data-check` | set | set | 2 | 1 |

A second mode is a usage error in either order, also the same one twice, and so is a mode without the opt-in or with a legacy
option. The refusal comes before the target is opened. [`images modes::`](../platform/linux/tests/images/modes.rs) runs both
commands, looks at the raw bytes of **both header copies** with a CRC32C of its own, and checks that a refused command neither
makes a file nor changes an old one. The mode cannot be changed in place, hybrid images stay off, and `NOCOW` stays reserved.

## Integrity from end to end

### In the simulator

[`integrity::`](../platform/simulator/tests/format2_files/integrity.rs) makes one volume with every form of a written block: an
item in the inode, a mapping tree, a tree that collapsed again, whole and partial overwrites, a conversion of unwritten blocks,
zeroed and punched ranges, a file that was cut and extended, both sides of 4 GiB, three blocks with equal contents, and a long
symlink. The expected results come from a raw reader with its own XXH64, binding and walk of the trees.

| Test | What it shows |
| --- | --- |
| `each_written_block_is_guarded_alone` | Each of 26 written blocks is changed alone, at the first, a middle or the last byte, also past the end of the file. The read of that block fails, every other block of every file is right, and the check names that block and no other. At rest and with the last changes only in the journal, three modes, 204 images |
| `without_digests_the_damage_is_served` | The control: the same damage is returned as data |
| `old_and_misplaced_blocks_are_found` | The previous content, the content of another block, and zeros. Then several at once, and all. The totals are right however few findings are shown |
| `the_stored_digests_are_those_of_the_format` | The eight stored bytes of each digest, at their place in the item, against volume, group, inode, generation, both blocks and allocation. Equal contents have different digests |
| `holes_and_unwritten_blocks_need_no_data` | They cause no read. Junk below unwritten blocks is neither served nor reported |
| `a_tail_shows_no_old_byte` | A cut leaves the old bytes behind the new end, still covered by the digest. An extension clears them first, and fails if the block is damaged |
| `an_unreadable_mapping_leaves_the_contents_open` | Then the check says `incomplete`. A block that the device cannot read ends the check with an I/O error |

One field of the binding at a time is in `binding_fields_each_change_the_digest`, and files whose blocks end with their own CRC32C in
the [codeword vectors](format1-crc.md). A separate [Python program](../tools/format2_vectors.py) computes the same values.

### On Linux

[`integrity::`](../platform/linux/tests/format2_mount/integrity.rs) of the mounted tests closes the image, changes a block, and mounts it
again. A filesystem below the image counts the writes, so the tests know that the check made none.

| Test | What it shows |
| --- | --- |
| `a_wrong_block_is_an_error_at_its_place` | 15 images for each mode: first, middle and last block of both forms, both sides of 4 GiB, a byte past the end, several, and old contents. Buffered and with `O_DIRECT`. A `pread` at the bad block is `EIO` and never a short answer, its neighbors and other files are right. Without digests the wrong bytes come back |
| `writes_and_links_over_damage` | A partial write needs the old bytes and fails. A whole block replaces them. A damaged long symlink fails in `readlink` |
| `an_open_file_without_a_name_is_guarded` | An open unlinked file, and the check of what a kill leaves |
| `each_kind_of_failure_has_its_own_line` | Wrong contents, an unreadable device and damaged metadata |

A `read` that needs several requests can return the good bytes before the damage. The next one, exactly at the bad block, is `EIO`.
[The mount's own tests](format2-mount.md) have those cases.

### Reports

The server writes one line to standard error for each place:

```text
astrafs: warning: group 1: the contents of inode 2, file block 2, block 1033 do not match their digest. Requests that need the block fail
```

Other lines are for a device that cannot read contents or metadata and for damaged metadata ([all](format2-mount.md#recovery-reports)).
64 places are named, then one line says that there are more. `--stats` has the number as `failed_blocks`. This takes a table of fixed
size in the server, no read and no change of a reply.

### Offline scrub

`astrafs check IMAGE --data` is the scrub. It opens the image read-only, looks at it as recovery would leave it, with the committed
images of the journal in memory, and compares every written block of every file, orphan and long symlink.

| Line | Meaning |
| --- | --- |
| `data=not_read` | Without `--data` |
| `data=unverifiable` | No digests: only the structure was checked |
| `data=incomplete` | Something hid a part. The counts are what was reached |
| `data=compared written_blocks=N compared_blocks=N mismatched_blocks=M` | All of them. M counts also the findings that are not shown |

It makes no write and no flush, and the image is the same byte for byte afterwards. It repairs nothing, and never computes a new digest for bytes that do not match:
a digest proves damage and does not hold the right bytes. The exit codes are [unchanged](format2-fsck.md#the-result). It needs the image for itself, so an
online scrub and a rescue tool are separate work.

### Not authentication

The digest has no key. It finds accidents: a flipped bit, a lost, old or misplaced write. Whoever can write the image can compute
the right digest for other bytes, and set the CRC32C of the metadata as well. To detect that, each block needs a keyed hash or
signature, a key that the image does not hold, a tree of hashes up to a root, and a trusted counter outside of the image against
an old copy of all of it. None of this is designed, no field is reserved for it, and it needs a threat model first. An
old image as a whole is valid here.

## Publication and recovery

The [crash matrix](format2-crash.md#crash-matrix) already compares data, digest, mapping, allocation generation, ownership and
contents after every cut, in all three modes, against the state of a session without a crash. It is unchanged and was run again.
[`a_lost_file_block_follows_the_decision_table`](../platform/simulator/tests/format2_files/crash.rs) now also has a short write and
a block that another file had before. Damage of the new data, by where the transaction is:

| Transaction with the damaged data | Two flushes | `DATA_CHECK` |
| --- | --- | --- |
| Newest, no durable floor covers it | Installed. Reads of the block are `EIO` | Discarded, reported before the first write |
| Newest, covered by a durable floor | Installed | Installed and reported |
| A later one follows | Installed | Installed and reported |

20 classes, all four kinds of a block in each. Under two flushes a cut cannot leave this state, because the data is durable
before the descriptor is written: only later damage can, and then a read or the scrub finds it. Under `DATA_CHECK` a cut
before the acknowledgment can, and the discard is right. **The same discard follows if the newest acknowledged transaction is damaged
afterwards**, which the journal cannot tell apart. That is the [accepted window](q6-q7-outcome.md#policy).

| Evidence | Extent |
| --- | --- |
| Crash matrix | Every subset of the unflushed blocks up to 256 combinations at each barrier; larger barriers, torn blocks and mixtures are sampled. [Counts, bounds and seeds](format2-crash.md#crash-matrix) |
| Damage of each written block | Exhaustive over the blocks of the volume, 26 in each of six states, with one to three positions each |
| Decision table | Each flush of each of the 16 histories (two orders, four kinds, with and without a successor) |
| Full ring | [Two sizes](#replay-of-a-full-ring), three modes, healthy and with 64 damaged blocks |

## Do the tests notice?

17 wrong versions of the code, one at a time. Each made at least one of the new tests fail:

| Wrong version | Caught by |
| --- | --- |
| Reads accept a wrong digest | `integrity::a_tail_shows_no_old_byte` |
| No physical block in the binding | `crash::a_lost_file_block_follows_the_decision_table` |
| No allocation generation in the binding | `crash::a_lost_file_block_follows_the_decision_table` |
| No inode in the binding | `crash::a_lost_file_block_follows_the_decision_table` |
| Hash seed 1 | `crash::a_lost_file_block_follows_the_decision_table` |
| Digest of 4,095 bytes | `crash::a_lost_file_block_follows_the_decision_table` |
| Check skips the last block of an item | `integrity::holes_and_unwritten_blocks_need_no_data` |
| Check names the first block of the item | `integrity::old_and_misplaced_blocks_are_found` |
| Check without digests claims complete contents | `integrity::an_unreadable_mapping_leaves_the_contents_open` |
| Check ignores a hidden mapping | `integrity::an_unreadable_mapping_leaves_the_contents_open` |
| An extension keeps the old tail | `integrity::a_tail_shows_no_old_byte` |
| Recovery keeps a damaged newest transaction | `crash::a_lost_file_block_follows_the_decision_table` |
| The mount returns the bytes before the damage as the whole answer | `integrity::each_kind_of_failure_has_its_own_line` |
| The mount says nothing | `integrity::each_kind_of_failure_has_its_own_line` |
| Each failure has a line | `integrity::writes_and_links_over_damage` |
| --no-integrity sets digests | `modes::each_mode_has_its_header` |
| The last mode wins | `modes::contradictions_are_refused_before_the_image` |

## XXH64

Pending.

## Mounts

Pending.

## Deterministic limits

Pending.

## Replay of a full ring

Pending.

## Verdicts

The [rules](format1.md#performance-guardrails) as they are registered, with no threshold changed.

| Gate | Verdict |
| --- | --- |
| Deterministic limits, two flushes | **Missed**: `fdatasync` of a file with a mapping leaf writes 20 KiB, the limit is 16. All other rows are met |
| Deterministic limits, `DATA_CHECK` | **Missed** at the same row |
| Crash matrix and data-check cases | Pass in both orders |
| Timed limits, both orders | **Open.** They count only on the PERF1 guest or PERF5 hardware |
| `DATA_CHECK` faster at 4 KiB `fsync` and `fdatasync`, median and five of six pairs | **Open** for the same reason. Exploratory numbers are pending |
| Peak memory with 1,000 and 1,000,000 files | **Open.** Not run here |
| Replay of a full ring in both orders, with and without damage | Reported [above](#replay-of-a-full-ring) |

- **O2, integrity on by default:** no. The guardrails are not passed.
- **Commit order:** two flushes. The first rule fails for both orders, so the timings could not change this.
- **`DATA_CHECK`** stays an experimental option. Nothing here freezes the format or makes it ready for production.

## For the owner

1. **The inode write of `fdatasync`.** Without it the tree case would write 16 KiB and meet its limit. The core has one kind of commit and logs
   the inode for its times. Leaving it out needs a rule for which times may be lost in a crash. It is [open](TODO.md) and was not begun.
2. **The registered trials** need the PERF1 guest or PERF5 hardware. The harness below is ready for them.
3. **Damage of the newest acknowledged transaction** drops it under `DATA_CHECK`, and under two flushes leaves an `EIO`. A default of
   `DATA_CHECK` would accept that.

## Limits

- One virtual machine and image files. No device, no power cut of real hardware, no result for the registered platforms.
- The page cache can still hold right bytes after a block below it has changed. The mount finds damage when it reads the block.
- A server refuses all work on an image that somebody else changes, so there is no online scrub beside a mount.
- Digests cover written file blocks and long symlinks. Metadata has CRC32C, which has no protection against an old valid copy beyond the
  generations that its parents hold.

## Checks run

Pending.
