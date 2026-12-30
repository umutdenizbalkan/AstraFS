# AFS-INTEGRITY1 · File data integrity and the commit order

On `ff4f862`, which was `main` when the work began and had no newer change. Format 2 stores an XXH64 digest for each written block,
if the image is made for it. This work closes gaps in the options, in the reports and in the evidence, measures the cost, and
applies the registered rules for the defaults. **The defaults stay: integrity off, two flushes.** The disk layout, the journal
order, durability, the acknowledgments and Q8 are as they were.

## Requirements, code and tests at the start

| Requirement | Code | State on `ff4f862` |
| --- | --- | --- |
| XXH64 in safe Rust without `std`, fixed buffer | [`xxh64.rs`](../core/src/format2/xxh64.rs) | Implemented and tested |
| Binding, seed, position and order of the digest | [`mapping.rs`](../core/src/format2/mapping.rs) | Implemented. Each field tested in the [codec](../core/tests/format2/fixtures.rs) and with [vectors](format1-crc.md). **Unproven** for whole images made by the real operations |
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

## Corrections after the first review

The first delivery of this work ended at `69dffab`. A review of it led to these changes. Each was looked at on that revision first:

| | Kind | On `69dffab` | How it was seen | Now |
| --- | --- | --- | --- | --- |
| **F1** | Defect in the core | A group in which a read failed was announced as finished. After a failed first tail it looked clean and completely compared. The check did return the error, and the commands showed no report | Reproduced with a sink that keeps every call | [No announcement](format2-fsck.md#results). Findings before the failed read are still passed on |
| **F2** | Wrong words in the output, the help and the API | `data=not_read` next to a `journal_data` finding for a block that was read. The help promised to read every block, also without digests | Reproduced with the command | `data=not_requested`, and the [two readers](format2-fsck.md#results) are described and tested apart. The same reads, counts and codes |
| **T1** | Gap in a test | The mounted file `inline` had a tree in both modes with digests, and an inline mapping only without. Wrong bytes without digests were compared by length | Reproduced by reading its inode record | A [fixture](#on-linux) whose stored form is checked, and exact bytes |
| **T2** | Gap in a test | The recovered full ring was compared with a model learned from itself. The reused block was only known to have been in use | Read in the source. A ring without its last overwrite passes the old comparison | [Bytes kept beside the volume](#replay-of-a-full-ring), and the former owner of the block |
| **T3** | Defect in the harness, wrong claim here | Each path kept to every second place of the order | From the rows of the run | [A balanced order](#order-of-the-runs) with a test, and the old rows labeled |
| **D1** | Wrong words | `failed_blocks` was described as a number of places. The loss under `DATA_CHECK` was told without its conditions | Five reads of one block count five | [The count](#reports) and [the window](#publication-and-recovery) are described, and the count is tested |

A second review found one more fault, in the harness of the mounted tests:

| | Kind | On `5b0e109` | How it was seen | Now |
| --- | --- | --- | --- | --- |
| **T4** | Defect in the test harness | The server writes a warning before it answers the failed request, and the harness read its pipe only after the end. With a small pipe both waited for each other | Reproduced with the real mount and a pipe of 8,192 bytes: the 64 places stopped after 55 answers, with a worker of the server waiting to write. The 65,536 bytes that Linux gives by default were enough | Standard error goes to a [temporary file](../platform/linux/tests/format2_mount/capture.rs) from the start. Tests with more than 1 MiB of warnings, a kill, an early end and a failed unmount |

The full run for T4 also met an older race: `a_full_group_with_data_check` got `ENOSPC` when it wrote a file again after removing it. A process that
another test starts has a copy of every open file until its own program begins. The removed file stayed open there and kept its blocks, so the server was
right. On `5b0e109` it failed in 2 of 12 runs with such processes beside it, and in none of 12 without them. The two tests of a full group now run
[in a process of their own](../platform/linux/tests/format2_mount/limits.rs), with the same assertions, and passed 18 of 18 times beside such processes.

No behavior of a mount changed, and neither did a layout, a digest, recovery, a limit or a default.

## Options

`astrafs format` and `mkfs.astrafs` take one of three modes after `--experimental-format2`:

| Option | `INTEGRITY`, `DATA_XXH64` | `DATA_CHECK` | Algorithm at 105 | Flushes of a commit with data |
| --- | --- | --- | ---: | ---: |
| none, or `--no-integrity` | clear | clear | 0 | 2 |
| `--experimental-digests` | set | clear | 2 | 2 |
| `--experimental-data-check` | set | set | 2 | 1 |

A second mode is a usage error in either order, also the same one twice, and so is a mode without the opt-in. The refusal comes before the target is opened. [`images modes::`](../platform/linux/tests/images/modes.rs) runs both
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
| `a_wrong_block_is_an_error_at_its_place` | 23 images for each mode: first, middle and last block of a mapping in the inode and of one in a tree, both sides of 4 GiB in both forms, the last byte and a byte past the end of each file, several blocks, and old contents. The test first reads the stored form of each file from its inode record. Buffered and with `O_DIRECT`. A `pread` at the bad block is `EIO` and never a short answer, its neighbors and other files are right. Without digests exactly the bytes of the changed image come back, up to the end of the file |
| `writes_and_links_over_damage` | A partial write needs the old bytes and fails. A whole block replaces them. A damaged long symlink fails in `readlink` |
| `an_open_file_without_a_name_is_guarded` | An open unlinked file, and the check of what a kill leaves |
| `a_failed_read_gives_no_report` | A tail, the ring, an anchor and file data of each of two groups cannot be read. The commands exit with 32 and 8, name the block, and print no part of a report. The next check is good |
| `each_kind_of_failure_has_its_own_line` | Wrong contents, an unreadable device and damaged metadata |

A `read` that needs several requests can return the good bytes before the damage. The next one, exactly at the bad block, is `EIO`.
[The mount's own tests](format2-mount.md) have those cases.

### Reports

The server writes one line to standard error for each place:

```text
astrafs: warning: group 1: the contents of inode 2, file block 2, block 1033 do not match their digest. Requests that need the block fail
```

Other lines are for a device that cannot read contents or metadata and for damaged metadata ([all](format2-mount.md#recovery-reports)).
64 places are named, then one line says that there are more. `failed_blocks` in `--stats` counts the failed requests and not the places: five
reads of one block have one line and add five. Two tests hold both apart, with [1, 64 and 70 places](../platform/linux/tests/format2_mount/integrity.rs)
that fail several times, and the lines [alone](../platform/linux/src/format2/report.rs). This takes a table of fixed
size in the server, no read and no change of a reply.

### Offline scrub

`astrafs check IMAGE --data` is the scrub. It opens the image read-only, looks at it as recovery would leave it, with the committed
images of the journal in memory, and compares every written block of every file, orphan and long symlink.

| Line | Meaning |
| --- | --- |
| `data=not_requested` | Without `--data`. The journal is verified all the same, and has [findings of its own](format2-fsck.md#results) |
| `data=unverifiable` | No digests: only the structure was checked |
| `data=incomplete` | Something hid a part. The counts are what was reached |
| `data=compared written_blocks=N compared_blocks=N mismatched_blocks=M` | All of them. M counts also the findings that are not shown |

It makes no write and no flush, and the image is the same byte for byte afterwards. It repairs nothing, and never computes a new digest for bytes that do not match:
a digest proves damage and does not hold the right bytes. The exit codes are [unchanged](format2-fsck.md#results). It needs the image for itself, so an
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
a block that held data of another file: the test keeps the blocks and allocation generations of that file before it is cut. Damage of the new data, by where the transaction is:

| Transaction with the damaged data | Two flushes | `DATA_CHECK` |
| --- | --- | --- |
| Newest, no durable floor covers it | Installed. Reads of the block are `EIO` | Discarded, reported before the first write |
| Newest, covered by a durable floor | Installed | Installed and reported |
| A later one follows | Installed | Installed and reported |

20 classes, all four kinds of a block in each. Under two flushes a cut cannot leave this state, because the data is durable
before the descriptor is written: only later damage can, and then a read or the scrub finds it. Under `DATA_CHECK` a cut
before the acknowledgment can, and the discard is right. The journal cannot tell this from
damage after the acknowledgment. So an acknowledged transaction can be lost to damage of its **file data**, but only if all of this holds:

- the image uses `DATA_CHECK`;
- the transaction is the newest of its group, with no valid one after it;
- no durable install floor covers it, so no checkpoint has made it safe. A mount [checkpoints an idle group](format2-mount.md#checkpoints-mounts-and-recovery)
  after five seconds by default;
- a block that it wrote is damaged, and recovery runs before any of this changes.

Then recovery reports and discards it with everything that shared it. This is the
[data-check window](format1.md#risks). With a successor or a durable floor the transaction stays, and a read of the damaged block is `EIO`,
as it always is under two flushes with digests. With integrity off, which is the default, there is no digest, and
nothing detects a silent change of file data: the wrong bytes are read.

**Damage of the journal is a separate policy.** The descriptor or an image of the newest uncovered transaction can be damaged in every
mode, and then it is lost under two flushes too. That is the [accepted window](q6-q7-outcome.md#policy) of Q6, and
these cases do not change it.

| Evidence | Extent |
| --- | --- |
| Crash matrix | Every subset of the unflushed blocks up to 256 combinations at each barrier; larger barriers, torn blocks and mixtures are sampled. [Counts, bounds and seeds](format2-crash.md#crash-matrix) |
| Damage of each written block | Exhaustive over the blocks of the volume, 26 in each of six states, with one to three positions each |
| Decision table | Each flush of each of the 16 histories (two orders, four kinds, with and without a successor) |
| Full ring | [Two sizes](#replay-of-a-full-ring), three modes, healthy and with 64 damaged blocks. The contents of the healthy ones against the acknowledged writes |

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

## Machine and method

The virtual machine of [METAPERF1](metaperf1.md#machine-and-method): 4 shared processors (Intel Xeon, 2.1 GHz), 15 GiB of memory, Linux 6.18.44, rustc
1.97.0, the release profile, image files on ext4 whose flushes are cheap. It is **neither the PERF1 guest nor PERF5 hardware**, so every
time below is **exploratory** and decides no gate. Nothing else ran beside the timings, and the timed builds have no counters.

| What | Command | Rows |
| --- | --- | --- |
| XXH64 | `cargo run --release -p astrafs-simulator --example metaperf digest`, three runs of 31 rounds | [digest](integrity1-digest.csv) |
| Mounts | `MATCHED_CPU=1 MATCHED_SMALL=1 MATCHED_MORE=1 bash platform/linux/examples/matched/run.sh WORK 6`, at that time with [v3 built in](format2-mount.md#the-reference-v3), in the [older order of the runs](#order-of-the-runs) | [matched](integrity1-matched.csv), [mounts](integrity1-mounts.csv) |
| Limits | `COST_ROUNDS=1000 cargo test --release -p astrafs-simulator --test format2_crash costs:: -- --nocapture` | Below |
| Traffic | `cargo test --release -p astrafs-linux --test format2_mount -- --ignored integrity::traffic --nocapture` | Below |
| Replay | `INTEGRITY1_RINGS=DIR cargo test --release -p astrafs-simulator --test format2_files replay:: -- --nocapture` makes the images. Each was copied, dropped from the page cache and mounted, 6 times in rotating order | [replay](integrity1-replay.csv) |

### Order of the runs

**The rows of the mounts below come from an order that is not balanced.** An earlier version of this page said that each path was once at
each place. That was wrong: the script rotated the paths and also turned every second trial around, so each path kept to every second
place. Its places in the six trials, from the [rows](integrity1-mounts.csv):

| Path | Places in trials 1 to 6 |
| --- | --- |
| Version 3 | 5, 5, 3, 3, 1, 1 |
| Off | 4, 6, 2, 4, 6, 2 |
| Digests | 3, 1, 1, 5, 5, 3 |
| `DATA_CHECK` | 2, 2, 6, 6, 4, 4 |
| ext4 | 1, 3, 5, 1, 3, 5 |
| XFS | 6, 4, 4, 2, 2, 6 |

`DATA_CHECK` ran before *digests* in two trials and after it in four, and only 12 of the 30 possible direct neighbors occur. The ratios
are computed correctly from the rows, but an effect of the place, of the time or of the run before is not balanced out of them. This is one
more reason why they are exploratory. They stay as they are. [A second run](#the-pairs-again-in-a-balanced-order) has the new order.

The script now takes the row 0, 1, 5, 2, 4, 3 and adds one to each number, modulo six, for each further trial. Over six trials each path is at
each place once, each of two paths is before the other three times, and each path follows each other one directly once. With a second
build each goes first in half of the trials of a path. `run.sh --order` prints the order without a mount, and
[a test](../platform/linux/tests/matched_order.rs) counts all of this in what it prints.

## XXH64

The core's own path: the 64 bytes of the binding, then the 4,096 of the block. Median of the three medians, with their range:

| Case | Time |
| --- | ---: |
| One bound block | 0.39 µs (0.39–0.43), about 10 bytes in a nanosecond |
| The same block after other data has replaced the first level of the cache | 0.45 µs (0.39–0.49), less the time to replace it |
| 32 bound blocks, for each | 0.44 µs (0.40–0.46) |
| CRC32C of one metadata block, for comparison | 1.16 µs (1.13–1.33) |

The two do not stand for each other: the CRC32C guards metadata, in all modes alike. A digest is about 0.5% of the 84 µs of
processor time of a first 4 KiB read, and 0.1% of the 400 µs of an overwrite with a sync. So the XXH64 of META2a stays, with no
faster variant and no dependency.

## Mounts

Six trials in the [older order](#order-of-the-runs), medians. *Off* and *digests* commit with two flushes. *In the inode* is a file of one block. *In a tree* is one of 64
blocks that begins with an extent for each. Version 3 cannot hold the fragmented and the small files.

| Operations a second | Version 3 | Off | Digests | `DATA_CHECK` | ext4 | XFS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 6,215 | 6,729 | 5,747 | 5,913 | 12,598 | 14,454 |
| 4 KiB overwrite, `fsync` | 1,447 | 1,181 | 1,322 | 1,328 | 5,128 | 7,715 |
| 4 KiB overwrite, `fdatasync` | 1,321 | 1,215 | 1,284 | 1,329 | 6,341 | 7,263 |
| 4 KiB, mapping in the inode, `fsync` | 1,599 | 1,197 | 1,279 | 1,509 | 6,270 | 8,022 |
| 4 KiB, mapping in the inode, `fdatasync` | 1,475 | 1,133 | 1,314 | 1,451 | 7,041 | 6,899 |
| 4 KiB, mapping in a tree, `fsync` | 1,544 | 1,256 | 1,389 | 1,347 | 5,668 | 6,944 |
| 4 KiB, mapping in a tree, `fdatasync` | 1,487 | 1,298 | 1,230 | 1,424 | 6,673 | 7,286 |
| 128 KiB overwrite, `fsync` | 662 | 537 | 549 | 538 | 1,602 | 2,104 |
| 128 KiB overwrite, `fdatasync` | 721 | 710 | 737 | 729 | 2,070 | 2,020 |
| 128 KiB, long extents, `fsync` | 713 | 716 | 728 | 764 | 2,095 | 3,154 |
| 128 KiB, long extents, `fdatasync` | 664 | 798 | 786 | 795 | 3,120 | 3,242 |
| 128 KiB, fragmented, `fsync` |  | 382 | 377 | 304 | 1,718 | 2,422 |
| 128 KiB, fragmented, `fdatasync` |  | 353 | 380 | 277 | 2,262 | 2,407 |
| Rename, directory `fsync` | 970 | 891 | 996 | 855 | 1,439 | 6,349 |
| Unlink of a 4 KiB file |  | 651 | 687 | 642 | 1,345 | 4,481 |
| Truncate of 4 MiB, fragmented |  | 184 | 181 | 175 | 584 | 1,294 |
| Truncate of 4 MiB, long extents |  | 564 | 559 | 544 | 785 | 1,555 |

**What each choice costs.** Median of the ratios inside the trials, and in how many of six it is above 1. A ratio of processor time below 1 is less work:

| Workload | Digests / off, op/s | Processor time | `DATA_CHECK` / digests, op/s | Processor time |
| --- | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 0.74, 2/6 | 1.19, 4/6 | 0.97, 2/6 | 1.08, 4/6 |
| 4 KiB overwrite, `fsync` | 1.10, 4/6 | 0.91, 0/6 | 1.00, 3/6 | 1.12, 4/6 |
| 4 KiB overwrite, `fdatasync` | 0.99, 3/6 | 0.97, 3/6 | 1.05, 5/6 | 1.03, 4/6 |
| 4 KiB, mapping in the inode, `fsync` | 1.10, 4/6 | 0.95, 1/6 | 1.13, 6/6 | 0.95, 1/6 |
| 4 KiB, mapping in the inode, `fdatasync` | 1.06, 5/6 | 0.92, 0/6 | 1.10, 5/6 | 0.96, 2/6 |
| 4 KiB, mapping in a tree, `fsync` | 1.06, 5/6 | 0.92, 2/6 | 0.99, 3/6 | 1.10, 6/6 |
| 4 KiB, mapping in a tree, `fdatasync` | 0.95, 3/6 | 1.03, 4/6 | 1.13, 4/6 | 1.01, 4/6 |
| 128 KiB overwrite, `fsync` | 0.97, 2/6 | 0.96, 2/6 | 1.02, 3/6 | 1.11, 5/6 |
| 128 KiB overwrite, `fdatasync` | 0.96, 2/6 | 1.03, 4/6 | 1.00, 3/6 | 1.06, 4/6 |
| 128 KiB, long extents, `fsync` | 1.09, 4/6 | 0.99, 2/6 | 1.08, 4/6 | 0.97, 2/6 |
| 128 KiB, long extents, `fdatasync` | 1.04, 3/6 | 0.97, 2/6 | 1.01, 4/6 | 1.03, 5/6 |
| 128 KiB, fragmented, `fsync` | 1.02, 4/6 | 0.98, 2/6 | 0.75, 0/6 | 1.53, 6/6 |
| 128 KiB, fragmented, `fdatasync` | 1.05, 5/6 | 0.93, 2/6 | 0.73, 0/6 | 1.58, 6/6 |
| Rename, directory `fsync` | 1.08, 4/6 | 0.95, 2/6 | 0.87, 1/6 | 1.16, 5/6 |
| Unlink of a 4 KiB file | 1.05, 5/6 | 0.96, 0/6 | 0.97, 1/6 | 1.04, 5/6 |
| Truncate of 4 MiB, fragmented | 0.96, 1/6 | 1.06, 6/6 | 0.98, 3/6 | 1.08, 4/6 |
| Truncate of 4 MiB, long extents | 1.00, 3/6 | 1.16, 5/6 | 0.93, 3/6 | 1.06, 4/6 |

- **Digests, both with two flushes:** the 4 KiB overwrites are at 0.95 to 1.10, and their processor time at 0.91 to 1.03. Digests cannot make them faster, so
  this is the noise of the machine, which hides their cost. The first read is at 0.74 with 2 of 6, and its processor time at 1.19. The
  0.4 µs of the hash do not explain 11 µs, and these reads vary most in every run. The trials do not settle that row.
- **One flush, both with digests:** 4 KiB overwrites are at 0.99 to 1.13. In the workloads that the rule names, `fsync` is at 1.00 and `fdatasync` at 1.05.
- **`DATA_CHECK` loses for 128 KiB overwrites of fragmented files:** 0.75 and 0.73, slower in all 12 pairs, with 53 to 58% more processor time. Its
  commits [hold more freed extents, and for longer](format1.md#data-check-commits). Whether that is the cause was not examined.

**A first complete run was thrown away**, because a build ran beside its first 21 seconds. It is no evidence, but it shows how little six trials decide
here: it had 1.26 and 1.12 for the two rows of the rule, six of six both times, and 0.87 and 0.84 for the fragmented files, again slower in all 12.

Processor time of the server for one operation, then the median and the 99th percentile of the latency:

| Workload | Off | Digests | `DATA_CHECK` |
| --- | ---: | ---: | ---: |
| First random 4 KiB read | 84 µs; 0.12 / 0.44 ms | 95 µs; 0.14 / 0.56 ms | 95 µs; 0.14 / 0.51 ms |
| 4 KiB overwrite, `fsync` | 422 µs; 0.78 / 1.80 ms | 371 µs; 0.69 / 1.76 ms | 406 µs; 0.69 / 1.67 ms |
| 4 KiB overwrite, `fdatasync` | 413 µs; 0.75 / 1.85 ms | 378 µs; 0.72 / 1.82 ms | 401 µs; 0.71 / 1.66 ms |
| 4 KiB, mapping in the inode, `fsync` | 400 µs; 0.77 / 1.83 ms | 378 µs; 0.70 / 1.72 ms | 353 µs; 0.64 / 1.27 ms |
| 4 KiB, mapping in the inode, `fdatasync` | 418 µs; 0.81 / 1.78 ms | 369 µs; 0.71 / 1.56 ms | 360 µs; 0.65 / 1.43 ms |
| 4 KiB, mapping in a tree, `fsync` | 391 µs; 0.73 / 1.67 ms | 357 µs; 0.66 / 1.55 ms | 402 µs; 0.70 / 1.63 ms |
| 4 KiB, mapping in a tree, `fdatasync` | 388 µs; 0.71 / 1.68 ms | 378 µs; 0.74 / 1.75 ms | 376 µs; 0.67 / 1.35 ms |
| 128 KiB overwrite, `fsync` | 1,081 µs; 1.48 / 4.06 ms | 1,032 µs; 1.53 / 4.07 ms | 1,169 µs; 1.41 / 4.18 ms |
| 128 KiB overwrite, `fdatasync` | 668 µs; 1.36 / 2.29 ms | 662 µs; 1.29 / 2.34 ms | 716 µs; 1.30 / 2.65 ms |
| 128 KiB, long extents, `fsync` | 678 µs; 1.35 / 2.42 ms | 710 µs; 1.32 / 2.35 ms | 679 µs; 1.26 / 2.55 ms |
| 128 KiB, long extents, `fdatasync` | 652 µs; 1.21 / 2.06 ms | 662 µs; 1.21 / 2.20 ms | 684 µs; 1.20 / 2.33 ms |
| 128 KiB, fragmented, `fsync` | 1,730 µs; 2.56 / 4.09 ms | 1,747 µs; 2.64 / 4.41 ms | 2,487 µs; 3.14 / 6.00 ms |
| 128 KiB, fragmented, `fdatasync` | 1,853 µs; 2.72 / 4.59 ms | 1,744 µs; 2.64 / 3.90 ms | 2,757 µs; 3.68 / 6.05 ms |
| Rename, directory `fsync` | 694 µs; 1.07 / 2.14 ms | 607 µs; 0.93 / 2.30 ms | 712 µs; 1.11 / 2.49 ms |
| Unlink of a 4 KiB file | 1,038 µs; 1.49 / 2.85 ms | 986 µs; 1.41 / 2.65 ms | 1,054 µs; 1.49 / 2.69 ms |
| Truncate of 4 MiB, fragmented | 4,035 µs; 5.02 / 6.29 ms | 4,328 µs; 5.34 / 6.05 ms | 4,514 µs; 5.62 / 6.20 ms |
| Truncate of 4 MiB, long extents | 758 µs; 1.64 / 2.14 ms | 861 µs; 1.63 / 2.17 ms | 882 µs; 1.74 / 2.08 ms |

**The pairs for the commit order:**

| `DATA_CHECK` / two flushes with digests | Trial 1 | Trial 2 | Trial 3 | Trial 4 | Trial 5 | Trial 6 | Median | Faster in |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB overwrite, `fsync` | 1.17 | 1.03 | 0.92 | 0.86 | 0.96 | 1.09 | **1.00** | 3 of 6 |
| 4 KiB overwrite, `fdatasync` | 1.20 | 1.05 | 1.05 | 0.86 | 1.19 | 1.02 | **1.05** | 5 of 6 |
| 4 KiB, mapping in the inode, `fsync` | 1.05 | 1.27 | 1.36 | 1.18 | 1.07 | 1.03 | **1.13** | 6 of 6 |
| 4 KiB, mapping in the inode, `fdatasync` | 1.25 | 1.06 | 1.13 | 1.08 | 1.27 | 0.89 | **1.10** | 5 of 6 |
| 4 KiB, mapping in a tree, `fsync` | 1.02 | 1.01 | 0.83 | 0.96 | 1.06 | 0.81 | **0.99** | 3 of 6 |
| 4 KiB, mapping in a tree, `fdatasync` | 1.13 | 1.13 | 1.21 | 1.16 | 0.95 | 0.97 | **1.13** | 4 of 6 |

#### The pairs again in a balanced order

The same command in the new order, six trials, alone on the machine. The virtual machine had moved to **another processor** (Intel Xeon, 2.8 GHz), so
these rows ([matched](integrity1-matched-balanced.csv), [mounts](integrity1-mounts-balanced.csv)) stand beside the others and are
not pooled with them:

| `DATA_CHECK` / two flushes with digests | Trial 1 | Trial 2 | Trial 3 | Trial 4 | Trial 5 | Trial 6 | Median | Faster in |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB overwrite, `fsync` | 1.11 | 1.44 | 1.13 | 0.88 | 0.91 | 1.23 | **1.12** | 4 of 6 |
| 4 KiB overwrite, `fdatasync` | 0.86 | 1.36 | 1.14 | 1.03 | 0.93 | 1.43 | **1.09** | 4 of 6 |
| 4 KiB, mapping in the inode, `fsync` | 1.03 | 1.24 | 1.05 | 1.03 | 0.96 | 0.95 | **1.03** | 4 of 6 |
| 4 KiB, mapping in the inode, `fdatasync` | 1.05 | 1.44 | 0.92 | 1.03 | 1.51 | 1.32 | **1.19** | 5 of 6 |
| 4 KiB, mapping in a tree, `fsync` | 0.96 | 1.22 | 0.90 | 0.79 | 1.04 | 0.79 | **0.93** | 2 of 6 |
| 4 KiB, mapping in a tree, `fdatasync` | 0.75 | 1.00 | 0.80 | 0.83 | 1.03 | 0.80 | **0.82** | 2 of 6 |
| 128 KiB, fragmented, `fsync` | 0.76 | 0.70 | 0.65 | 0.71 | 0.88 | 0.69 | **0.70** | 0 of 6 |
| 128 KiB, fragmented, `fdatasync` | 0.67 | 0.72 | 0.68 | 0.71 | 0.80 | 0.68 | **0.70** | 0 of 6 |

Neither row of the rule reaches five of six, as before. The fragmented files are slower with one flush in all 12 pairs again. For the other rows the
two runs do not agree with each other, and *digests* against *off*, which cannot be faster, is at 1.02 and 1.12 for the two rows
of the rule. No verdict changes.

#### Against version 3 and XFS

The first run beside the timed limits, which count only on the registered machines. Ratio to version 3 and in how many of six trials it was faster, and
the median lead of XFS:

| Against version 3 | Limit | Off | Digests | `DATA_CHECK` | XFS / off | XFS / digests | XFS / `DATA_CHECK` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 0.95 off, 0.90 on | 1.16, 5/6 | 1.02, 3/6 | 0.95, 2/6 | 1.7 | 2.2 | 2.3 |
| 4 KiB overwrite, `fsync` | 1.0 | 0.85, 2/6 | 1.00, 3/6 | 0.94, 2/6 | 6.3 | 5.4 | 5.7 |
| 4 KiB overwrite, `fdatasync` | 1.0 | 0.90, 1/6 | 0.97, 3/6 | 1.01, 4/6 | 6.0 | 5.3 | 5.2 |
| 128 KiB overwrite, `fsync` | 1.0 | 0.82, 2/6 | 0.84, 1/6 | 0.85, 1/6 | 4.1 | 3.9 | 3.7 |
| 128 KiB overwrite, `fdatasync` | 1.0 | 0.97, 3/6 | 0.97, 3/6 | 1.04, 4/6 | 2.9 | 2.9 | 2.9 |
| Rename, directory `fsync` | 1.0 | 0.97, 1/6 | 0.94, 2/6 | 0.84, 2/6 | 6.9 | 6.4 | 7.4 |

On this machine no mode would meet all of them. ext4 and XFS run in the kernel.

### Traffic by phase

200 random 4 KiB overwrites, each with a sync, on a mount whose image lies on a filesystem that records each request. `fsync` and
`fdatasync` have the same counts:

| | Off | Digests | `DATA_CHECK` |
| --- | ---: | ---: | ---: |
| In the inode, one commit | 4 writes, 16 KiB, 2 flushes | the same | 4 writes, 16 KiB, **1 flush** |
| In a tree, one commit | 5 writes, 20 KiB, 2 flushes | the same | 5 writes, 20 KiB, **1 flush** |
| Checkpoints between them, in the inode / in a tree | 2 / 3 with 14 / 24 writes, 6 / 9 flushes | the same | the same |
| Unmount | 7 / 8 writes, 3 flushes | the same | the same |
| Reads during the overwrites | 2 / 3 | the same | the same |
| Mount and recovery of a clean image | 519 reads, 2 writes, 2 flushes | the same | the same |

A commit is what an acknowledged sync waits for. In this test the digests fit into blocks that are written anyway. Large files need [more
mapping leaves](#space).

### Space

Counted by `astrafs check --data` after an unmount. Tree blocks include those of the other trees, and the last column is what digests add for
each byte of data:

| File | Mappings | Tree blocks, off | With digests | Added |
| --- | ---: | ---: | ---: | ---: |
| 256 MiB, written in order | 2,048 | 47 | 296 | 0.38% |
| 64 MiB, single blocks in random order | 16,384 | 267 | 312 | 0.27% |

[FORMAT1](format1.md#space-accounting) calculates 0.2 to 1.3% for full leaves, and twice that for half full ones. Both orders have the same numbers.

## Deterministic limits

With real trees in the simulator, equal in debug and release, and run in CI:

| Synced operation | Where the mappings are | Bytes, all modes | Limit | |
| --- | --- | ---: | ---: | --- |
| 4 KiB overwrite and `fsync` | in the inode | 16 KiB | 20 KiB | Met |
| | in a leaf | 20 KiB | 20 KiB | Met |
| 4 KiB overwrite and `fdatasync` | in the inode | 16 KiB | 16 KiB | Met |
| | in a leaf | **20 KiB** | 16 KiB | **Missed** |
| 128 KiB overwrite and sync | in the inode, digests off | 140 KiB | 144 KiB | Met |
| | in a leaf | 144 KiB | 144 KiB | Met |
| Rename in one directory | one / two inode leaves | 12 / 16 KiB | 16 KiB | Met |

Flushes are 2 and 1, and 1 for a rename in both orders. All flush limits are met. The missed row is the known one, in every mode, and its
limit was not changed. [Longer workloads](format2-crash.md#longer-workloads) gave the same numbers as before.

## Replay of a full ring

The default ring of 1,024 blocks, filled with overwrites until no transaction fits: 228 or 229 transactions with 922 or 923 of 1,020
blocks. Then the power fails. *Damaged* blocks are current blocks of the file that older transactions wrote.

| New data of a transaction, mode | Damaged | Blocks read | Mount, ms | Processor, ms | Over a clean mount, ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| 4 KiB, Off, two flushes | 0 | 1,025 | 15.1 (14.0–21.5) | 13.4 | 4.9 |
| 4 KiB, Off, two flushes | 64 | 1,025 | 15.2 (13.3–17.5) | 13.5 | 4.3 |
| 4 KiB, Digests, two flushes | 0 | 1,025 | 14.5 (13.8–16.3) | 13.1 | 4.4 |
| 4 KiB, Digests, two flushes | 64 | 1,025 | 15.9 (14.4–20.6) | 13.8 | 5.4 |
| 4 KiB, `DATA_CHECK` | 0 | 1,253 | 21.4 (19.8–24.7) | 17.0 | 10.5 |
| 4 KiB, `DATA_CHECK` | 64 | 1,253 | 21.1 (19.2–24.8) | 16.9 | 10.2 |
| 16 KiB, Off, two flushes | 0 | 1,025 | 15.8 (14.1–18.8) | 14.0 | 4.9 |
| 16 KiB, Off, two flushes | 64 | 1,025 | 15.9 (14.0–19.1) | 14.3 | 4.7 |
| 16 KiB, Digests, two flushes | 0 | 1,025 | 16.2 (15.5–18.1) | 14.2 | 5.6 |
| 16 KiB, Digests, two flushes | 64 | 1,025 | 16.5 (13.9–18.7) | 15.4 | 5.7 |
| 16 KiB, `DATA_CHECK` | 0 | 1,937 | 26.2 (23.7–36.4) | 21.5 | 14.4 |
| 16 KiB, `DATA_CHECK` | 64 | 1,937 | 26.7 (25.1–29.5) | 21.3 | 15.9 |

- Every replay writes 698 to 700 blocks and flushes 4 times, whatever the order and the damage.
- `DATA_CHECK` also reads each new data block once: 228 or 912 more. That took about 5 ms more here for 4 KiB and 10 ms for 16 KiB.
- **Damage does not make it slower.** `DATA_CHECK` finds all 64 and reports each. Two flushes read no data and report none. There a read or `check --data`
  finds them, if the image has digests.
- 1 MiB for each transaction does not fill the ring under `DATA_CHECK`: the [limit of data blocks to verify](format1.md#recovery-bounds) asks for a
  checkpoint after three. The largest case here has 912 of them.
- A clean mount took 10.1 ms.

[`replay::`](../platform/simulator/tests/format2_files/replay.rs) checks the counts, the damage that recovery reports, and the state afterwards from the bytes alone. `a_full_ring_loses_nothing` keeps the
bytes of all acknowledged writes beside the volume and compares the whole recovered file with them, for both sizes in all three modes. It also
cuts the newest transaction off: the file then has the same size and is sound, and only the kept bytes show that the last overwrite is missing.

## Verdicts

The [rules](format1.md#performance-guardrails) as they are registered, with no threshold changed.

| Gate | Verdict |
| --- | --- |
| Deterministic limits, two flushes | **Missed**: `fdatasync` of a file with a mapping leaf writes 20 KiB, the limit is 16. All other rows are met |
| Deterministic limits, `DATA_CHECK` | **Missed** at the same row |
| Crash matrix and data-check cases | Pass in both orders |
| Timed limits, both orders | **Open.** They count only on the PERF1 guest or PERF5 hardware |
| `DATA_CHECK` faster at 4 KiB `fsync` and `fdatasync`, median and five of six pairs | **Open** for the same reason. Exploratory: 1.00 with 3 of 6, and 1.05 with 5 of 6. In a [balanced order](#the-pairs-again-in-a-balanced-order): 1.12 and 1.09, 4 of 6 each. Neither would be enough |
| Peak memory with 1,000 and 1,000,000 files | **Open.** Not run here |
| Replay of a full ring in both orders, with and without damage | Reported [above](#replay-of-a-full-ring) |

- **O2, integrity on by default:** no. The guardrails are not passed.
- **Commit order:** two flushes. The first rule fails for both orders, so the timings could not change this.
- **`DATA_CHECK`** stays an experimental option. Nothing here freezes the format or makes it ready for production.

## For the owner

1. **The missed `fdatasync` limit**, 20 KiB against 16. One of the five blocks is the inode leaf, which is logged for its times. In this mount `fdatasync`
   cannot leave it out: each write has already committed, with its inode, when `fsync` or `fdatasync` arrives. A change needs a policy for times first, in a
   [design review of its own](TODO.md). Nothing was begun here.
2. **The registered trials** need the PERF1 guest or PERF5 hardware. The harness below is ready for them.
3. **The [data-check window](#publication-and-recovery).** Damaged file data drops the newest acknowledged transaction under `DATA_CHECK` if nothing follows it and
   no durable floor covers it. Two flushes with digests keep it and answer `EIO`. A default of `DATA_CHECK` would accept that window.
4. **Fragmented 128 KiB overwrites** are about a quarter slower with one flush here. The rules look at them only through the limit against version 3, which
   cannot hold such a file.

## Limits

- One virtual machine and image files. No device, no power cut of real hardware, no result for the registered platforms.
- The page cache can still hold right bytes after a block below it has changed. The mount finds damage when it reads the block.
- A server refuses all work on an image that somebody else changes, so there is no online scrub beside a mount.
- Digests cover written file blocks and long symlinks. Metadata has CRC32C, which has no protection against an old valid copy beyond the
  generations that its parents hold.

## Checks run

On the machine above:

| Check | Result |
| --- | --- |
| Workspace, debug | 966 tests pass, and the documentation tests. 158 are ignored there: those that need FUSE, most of which run in the third row, and long ones by hand. The two tests of the full ring came later and pass in both builds |
| Simulator suites and codecs, release | 657 pass |
| `format2_mount`, `format2_chunk` and the server's own mounted tests, release with debug assertions | 93 pass, after the correction below |
| 21 fuzz targets, 4,096 inputs each, and 14 runs with other seeds | Pass |
| Golden images and codec vectors against the Python programs | Pass |
| Core for x86-64, AArch64 and RISC-V without an operating system | Builds |
| Clippy with warnings as errors for the workspace and the fuzz targets, format, documentation, headers | Pass |

`an_open_file_without_a_name_is_guarded` failed once in the full run. The test had looked at the image before the background had removed the unlinked
file. It waits now, and passed 25 times in a row on an overloaded machine. The code under test did not change.

Not run here: any device, the registered machines, and FSTESTS, whose [last results](format2-mount.md) are older. CI runs the suites
on x86-64 and AArch64. The native RISC-V pilot has the tests of the digests and the decision table, and no mount.

