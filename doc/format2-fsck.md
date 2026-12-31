# AFS-META2c.5 · Format 2 FSCK, summary repair and golden images

**Fifth part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** `astrafs check` and `fsck.astrafs` judge a whole format 2 volume without
writing to it. `astrafs repair COPY --summaries` rewrites summary blocks and nothing
else. Ten small volumes are stored in the repository with the report they must give.

To try the checker, unpack a [golden image](#golden-images) or [make a volume](format2-mount.md#use):

```sh
python3 tools/format2_golden.py orphans /tmp/orphans.afs
cargo run --locked -p astrafs-linux --bin astrafs -- check /tmp/orphans.afs --data
```

## What it judges

The checker judges **the state that recovery would leave**. It runs the same
[phase 1](format1.md#commit-and-selection) as recovery, keeps the images that recovery
would install in memory, and reads every home through them. It never replays: the core
function takes a reader without a write, and the Linux command holds a shared lock.

The [header selector](format1.md#volume-header) decides whether there is a volume. Until [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) other images
went to the older checker. Now another version, a blank image and a damaged header [each have an answer of their
own](management.md#images-that-are-not-format-2).

For each group, in this order:

1. all four tail blocks and the whole ring, with [gap evidence](format1.md#gap-evidence);
2. the anchor, then the inode tree into a table with one slot for each inode;
3. the orphan tree against that table;
4. the inode tree again, now with the names or mappings of each inode;
5. link counts, names, and the way from each directory up to the root;
6. the bitmap against the owners found, then the summaries and the free count.

The trees are walked here with the [codecs](format2-codecs.md) and nothing else. No
conclusion of the allocator, of a tree reader or of the reclaimer is used.

**Damage does not stop the check.** A damaged block hides what lies below it. The rest is
still checked, and rules that need the hidden part are left out. The report names each
part that was left out as `unchecked`. Groups do not depend on each other. A check with a part
left out is never `clean`.

**Valid and not reported:** leaves with one record, nodes with one child, separators
below the first key of their block, a mapping past the end of a file, a truncate that
goes on, files without names that have an orphan record, and a `Truncate` record with
nothing left to free, which the next step of [reclamation](format2-orphans.md) removes.

## Results

The exit codes were taken over from the [older checker](fsck.md#results).

| Status | `astrafs check` | `fsck.astrafs` | When |
| --- | --- | --- | --- |
| `clean` | 0 | 0 | Nothing to report but notes |
| `degraded` | 1 | 4 | Only a redundant or derived block is wrong |
| `replay_required` | 2 | 4 | The ring has transactions to install, or one to discard. The state after recovery is right |
| `replay_required_degraded` | 3 | 4 | Both |
| `unsupported` | 8 | 8 | Unknown features, a hybrid image or a header of another version, and nothing worse |
| `resource_limit` | 16 | 8 | Memory did not suffice, and no broken rule was found before that |
| `corrupt` | 4 | 4 | Any other rule is broken, also if memory ran out |
| `io_error` | 32 | 8 | A read failed. The partial report is not shown |

A program that uses the core directly gets the findings and the report of each group as the check goes on. The group in which a
read fails [gets no report](../platform/simulator/tests/format2_fsck/events.rs), and the call returns the group, the block and the
error. The reports of the groups before it stay valid.

**The worst finding decides,** in the order of the table up to `corrupt`: a broken rule outranks a
shortage of memory, and a shortage outranks an unknown feature, a pending replay and
damage to redundant blocks. The volume and each of its groups follow the same order, so
one corrupt group makes the volume `corrupt` even if another group ran out of memory. The
report keeps the `resource` finding and the `unchecked` part in every case. A
shortage can hide damage that the check did not reach, so `resource_limit` says
nothing about the rest.

A line of the report names the rule, the group, and the block and the inode where they
are known:

```text
finding=link_count group=1 inode=3 stored=4 found=3
```

At most 8 findings of one rule in one group are shown. `omitted_findings` then counts
the rest, and one `count` line for each rule gives the totals. The status rests on
all of them. `--data` also compares each written file block with its digest. An image without digests has nothing to compare, and
then no file block is read.
`fsck.astrafs` has no such option.

A digest finding also names the block in the file, here block 7 of inode 3:

```text
finding=digest group=1 block=1319 inode=3 logical=7 cause=…
```

**What `--data` did** is one line after that of the volume:

```text
data=compared written_blocks=17 compared_blocks=17 mismatched_blocks=0
```

| `data=` | Meaning |
| --- | --- |
| `not_requested` | The check ran without `--data`, so the mapped blocks were not compared |
| `unverifiable` | The image has no digests, so there is nothing to compare with. `status=clean` covers the structure only |
| `incomplete` | Something hid a mapping, memory ran out, or a journal was not usable. The counts cover what was reached |
| `compared` | Every written block of every file and long symlink was read and compared. `mismatched_blocks` counts the wrong ones, also those whose findings are omitted |

**The scan of the journal is separate and always runs.** Recovery has to know whether the data of a pending `DATA_CHECK` commit is
there, so every check looks at those blocks, with and without `--data`. If the transaction has to stay, because a valid one
follows or a durable floor covers it, all of its blocks are read and compared, unless a read fails or memory runs out. If it is the newest and neither holds, the scan stops at the
first block that does not match, because that already discards it. The rest of its blocks need not be read. A block that is wrong although its transaction
stays is `finding=journal_data`, and it is in none of the three counts. So `data=not_requested` can stand next to `journal_data`:
the damage is real, and the rest of the contents was not looked at. With `--data` a block that is still mapped is read again, and has
a `digest` finding too. If the newest transaction is the damaged one and no durable floor covers it, recovery would discard it: that
is neither finding, and `--data` compares the blocks of the state before it. The tests
[count the reads](../platform/simulator/tests/format2_fsck/scrub.rs) and
[compare the lines](../platform/linux/tests/format2_check.rs).

The exit codes are the same as before. A wrong block is `corrupt`, 4. An image without digests can only be `clean` in its
structure, so scripts that need the contents have to look for `data=compared`. The [scrub](integrity1.md#offline-scrub) has
the tests.

## Rules and their tests

Each rule has at least one case in
[cases.rs](../platform/simulator/tests/format2_fsck/cases.rs). A case takes a golden
image, changes stored bytes, seals the block again, and names **all** findings that must
follow, with block, inode and reason. `each_rule_has_its_finding` compares them in the
[core](../platform/simulator/tests/format2_fsck/damage.rs), and fails if a rule has no
case. `each_rule_has_its_line_and_exit_code` runs
[both commands](../platform/linux/tests/format2_check.rs) on the same images and compares
the lines, the two exit codes and that the file is unchanged.

| Rule | Meaning | Status | Cases |
| --- | --- | --- | --- |
| `header_copy` | One header copy cannot be used | degraded | header copy |
| `features` | Unknown read-only features | unsupported | read-only feature |
| `tail_copy` | A copy of the selected tail is lost. Recovery [restores it](format1.md#commit-and-selection) | degraded | lost tail copy; bad tail copy and work |
| `tail_block` | Another tail block is neither valid nor as the format left it | degraded | bad older tails |
| `journal` | Recovery refuses the group | corrupt | no tail; tail copies differ; tails that do not follow; lost descriptor; lost image that others follow |
| `hybrid` | The ring names a hybrid image | unsupported | hybrid image |
| `journal_data` | A data block of an accepted transaction fails its digest | corrupt | committed data lost |
| `counters` | The publication count or the epoch has no next value | corrupt | last epoch |
| `anchor` | The anchor fails its checks | corrupt | anchor; anchor fields |
| `tree` | A tree block fails its checks, alone or against its parent | corrupt | inode leaf; inode record; height; directory leaf; owner of a tree; future block; key range of a leaf; key range of a node; a block is its own child; two ways to one child; mapping state; mapping generation |
| `root` | Inode 1 is missing | corrupt | no root directory |
| `next_inode` | An inode number is not below the anchor's next one | corrupt | no root directory |
| `inode_count`, `directory_count` | The exact counts of the anchor | corrupt | inode count; directory count |
| `block_count` | An inode charges another number of blocks than it owns | corrupt | block count; block count of a tree |
| `directory_size` | The size of a directory is not that of its tree | corrupt | directory size |
| `device_number` | A device number that Linux cannot use | corrupt | device number |
| `overlap` | Two mappings of a file cover one logical block | corrupt | mappings overlap |
| `entry_key` | A key does not follow from its name | corrupt | key of a name; a control with another position in the right bucket |
| `duplicate_name` | A directory has a name twice | corrupt | name twice |
| `entry_target` | An entry names an inode that does not exist | corrupt | name of nothing |
| `entry_type` | The type in an entry is not that of the inode | corrupt | type of an entry |
| `parent` | A directory names another parent than the one that holds it | corrupt | parent; directory with two names; name of the root |
| `directory_names` | A directory has more than one name, or the root has one | corrupt | directory with two names; name of the root |
| `link_count` | The stored count is not the number of links | corrupt | link count; link count of a directory; name of nothing |
| `cycle` | Directories contain each other. One of them is named | corrupt | cycle |
| `unreachable` | A directory has no way to the root. Only the top of the lost part is named | corrupt | lost directory; no root directory |
| `orphan_inode` | A record names no inode | corrupt | orphan without an inode |
| `orphan_missing` | An inode without links has no record | corrupt | orphan without a record; removed directory with entries |
| `orphan_kind` | The kind contradicts the links or the type | corrupt | kind of an orphan; truncate of a directory |
| `orphan_cursor` | The cursor contradicts the size or a mapping | corrupt | cursor behind a mapping; cursor in the file |
| `removed_directory` | A directory without links has entries | corrupt | removed directory with entries |
| `double_use` | Blocks with two owners | corrupt | two owners; two ways to one child |
| `leak` | The bitmap calls blocks used that nothing owns | corrupt | leak; two owners |
| `marked_free` | The bitmap calls blocks free that something owns | corrupt | used and marked free |
| `bitmap` | A bitmap block fails its checks | corrupt | bitmap; bitmap of fixed blocks |
| `summary_block`, `summary_entry` | A summary differs from the bitmap | degraded | summary block; summary entry |
| `clean_flag` | A tail promises an exact free count, and it is not | degraded | clean flag |
| `free_count` | The advisory count of the anchor is behind. A note, because an allocation does not log the anchor | none | free count behind |
| `digest` | A file block fails its digest, only with `--data` | corrupt | file data; the same damage without `--data` as a control |
| `unchecked` | A part was left out. Another finding gives the reason and the status | never clean | each case with hidden parts |
| `resource` | Memory did not suffice | `resource_limit`, or `corrupt` with a broken rule | `too_little_memory_is_never_clean`, `damage_with_too_little_memory`, `a_corrupt_group_next_to_a_shortage` in [bounds.rs](../platform/simulator/tests/format2_fsck/bounds.rs) |

Fields inside one block are checked by the codecs, and the
[codec tests](format2-codecs.md) break each of those rules alone. Here such damage is one of
`tree`, `anchor`, `bitmap`, `summary_block` or `journal`, and the report names the field.
Images whose headers give no volume (both copies damaged, unknown features, impossible
geometry, a file that is too short) are in `headers_that_do_not_open`.

### Checks that earlier records left to this milestone

| Left open by | Check | Now |
| --- | --- | --- |
| [Codecs](format2-codecs.md) | Report of both header copies | header copy |
| Codecs | Next inode, exact counts, free count against summaries | no root directory; inode count; directory count; free count behind; clean flag |
| Codecs | Child levels and key ranges across nodes | height; key range of a leaf; key range of a node |
| Codecs | Link counts, directory sizes, parents, device numbers | link count; directory size; parent; device number |
| Codecs | Orphan records against inodes, links and cursors | the five orphan cases |
| Codecs | Target types, reachability | type of an entry; lost directory; cycle |
| Codecs | Overlap across leaves, bitmap agreement | mappings overlap; leak; used and marked free |
| Codecs | Summary report and rebuild | summary block; summary entry; [repair](#summary-repair) |
| [Tree walks](format2-trees.md) | Other subtrees of a lookup, bitmap ownership, counters, references between trees | [every tree is walked](#what-it-judges); two owners; two ways to one child |
| Tree walks | Repair of entries for untouched bitmap blocks | `preview_then_apply` |
| [Namespace](format2-namespace.md) | Recount of links, sizes, parents and buckets | link count; directory size; parent; key of a name; name twice |
| [Mappings](format2-mappings.md#ownership) | A mapping outside the plan names a released block, or shares one | used and marked free; two owners |
| Mappings | Two old mappings name one block | two owners |
| Mappings | An old mapping was changed by hand | mapping state; mapping generation; mappings overlap; with `--data` also the digest, which [binds](format1.md#digest-and-binding) place and allocation |
| Mappings | An allocated block that no mapping names | leak |
| Mappings | Recount of blocks; sparse leaves and nodes with one child are valid | block count; golden image `sparse-trees` |
| [Orphans](format2-orphans.md) | An inode with no links that no operation meets | orphan without a record |
| Orphans | Wrong block count in a file that stays, two owners, a leaf that the bitmap calls free | block count; two owners; used and marked free |
| [Journal](format2-journal.md#journal-damage) | A home that kept an older valid version after a checkpoint | [Stale homes](#stale-homes) |
| [Verification plan](format1.md#verification-plan) | Masked leaves, unused slots, record CRCs, chain conflicts, invalid features and algorithms | inode leaf; inode record; the `journal` cases; `headers_that_do_not_open`; the codec tests |

### Stale homes

A lost write can leave a home in an older, valid state. No checksum sees that, and
[O8](format1.md#o8-lost-metadata-writes) leaves it to FSCK. `stale_homes` recovers the
three `pending` images and puts each changed home back into its older state, one at a
time. The checker found **all 27**: 24 as corrupt, and the 3 summary blocks as degraded.

That is not a proof for every lost write. A block whose old and new state fit
the rest of the volume equally well is not found, for example a leaf where only
times changed. The [accepted window](q6-q7-outcome.md#policy) of the newest
transaction cannot be found either: a volume without that transaction is a
right one.

## Memory and work

The caller owns all memory. A table that cannot grow ends the check of its
group with a `resource` finding.

| Part | Size | For the smallest ring, J = 512 |
| --- | --- | --- |
| Pages for the pinned images | One page for each image in the ring, at most R - K | 505 pages, 2,020 KiB. Only the images present are taken |
| Records and damage list | The [recovery reservation](format1.md#recovery-bounds) | 508 and 510 entries |
| Owners | 1 bit for each dynamic block of the largest group | 32 KiB for each GiB of group |
| Inodes | 32 bytes for each inode of the largest group | 32 MiB for 2^20 inodes |
| Fixed pages | 27 pages | 108 KiB |
| Stack, x86-64 release | [13.6 KiB](#stack-ceilings) | |

Each group uses the same memory again, so the largest group decides. The need for inodes is
exact: `too_little_memory_is_never_clean` tries every smaller table on every golden
image. The Linux command takes its tables from the heap. A refused allocation gives a `resource`
finding. `refused_memory` shows it with both real commands, limited to 64 MiB, on a sparse
image that claims 4 TiB: `resource_limit` for a sound journal, and `corrupt`, 4 and 4, for
one whose epoch has no next value.

`damage_with_too_little_memory` runs every [damaged image](#rules-and-their-tests) with
smaller tables of inodes, owners, images and records. The status is `corrupt` exactly
where a broken rule was met, and else `resource_limit`. A broken rule that
a short check reports is in the full report too. The fuzz target asserts the same.

| Blocks | Read |
| --- | --- |
| Four tails | Twice |
| Ring | Once, all of it: 508 blocks at J = 512 |
| External data of pending `DATA_CHECK` transactions | At most once, with and without `--data`: all of it if the transaction is followed or covered, otherwise up to the first block that does not match |
| Anchor, bitmap, summaries, directory, mapping and orphan trees | Once |
| Inode tree | Twice |
| File data that is mapped after this selection | Once with `--data` and digests, otherwise never |

A pinned home is taken from memory and not read. **Bounds on hostile images.** There is
no recursion. A tree block that passes its checks is entered once in a pass, because
owner and key range are its own. A reference that fails costs one read, and after twice
as many as the group has blocks the walk ends as `unchecked`. Owners are recorded for at
most twice as many blocks as the group has. A step therefore never repeats for a number
that only the image claims. The random tests assert that a check reads fewer than four
times the blocks of the volume plus 1,100 for each group.

## Summary repair

`astrafs repair COPY --summaries` lists the summary blocks that differ from the bitmap.
A final `--apply` rewrites them in place. The command is for format 2 only.

| Condition | Result |
| --- | --- |
| Something needs replay | Refused: `Replay` |
| Any finding other than the summaries, the clean flag and the free count, in any group | Refused: `Finding(...)` |
| Nothing wrong | `unchanged` |
| Summary blocks wrong | `planned`, or with `--apply` `applied` |

A refusal exits with 4 and has written nothing. The repair reads the bitmap homes again,
builds each wrong block, writes them, flushes once and then checks the whole volume. A
failed check exits with 32. With `--apply` it also flushes when nothing is wrong. A
repair that was stopped may have left good blocks in a cache that never reached the
disk.

**The free count stays.** It is in the anchor, which is not derived data, and it may
lag. The check reports it and the repair does not touch it. A wrong `clean_flag` therefore stays
degraded until a checkpoint. The status after such a repair is `degraded`, and the
repair itself has succeeded.

[summaries.rs](../platform/simulator/tests/format2_fsck/summaries.rs) uses three groups,
each with another kind of damage:

| Test | What it covers |
| --- | --- |
| `preview_then_apply` | The preview writes and flushes nothing. The repair makes three writes and one flush, and no other byte changes |
| `an_error_at_every_step`, `a_power_cut_at_every_step`, `a_kernel_crash_at_every_step` | A fault before and after each operation. Before the first write nothing has changed. After it only summaries are wrong, and the next repair finishes. A debug build takes one read in 29 |
| `torn_at_the_flush` | Every subset of the three blocks, each block torn at each sector from both ends, and 64 random sector masks |
| `a_misdirected_write_fails_the_recheck` | A write that lands on a bitmap or in free space |
| `refusals_write_nothing`, `the_free_count_stays` | The table above |

**Not in this milestone**, each with an entry in the [checklist](TODO.md): header
repair, replay, bitmap rebuild, the free count and orphan reclamation for format 2.
The older actions `--header`, `--replay` and `--catalog` are gone, and using one is a usage error.

## Golden images

The [images](../platform/simulator/tests/golden) are made by
[gallery.rs](../platform/simulator/tests/format2_fsck/gallery.rs) with the real format, name,
file, orphan and journal code, and with fixed identities and times. `sparse-trees` is
planted block by block, because this writer never makes such trees.

| Image | Blocks | Stored bytes | Contents |
| --- | --- | --- | --- |
| `fresh` | 617 | 4,978 | As the format leaves it |
| `filled-plain` | 817 | 73,224 | Directories, files with several names, long names in a tree of two levels, and small, sparse, unwritten and tree-mapped files. No integrity, two flushes |
| `filled-digests` | 817 | 73,750 | The same with digests, two flushes |
| `filled-data-check` | 817 | 73,750 | The same with digests and the one-flush order |
| `pending-plain` | 817 | 92,035 | `filled-plain` with four transactions that only the ring holds |
| `pending-digests` | 817 | 92,853 | The same with digests |
| `pending-data-check` | 817 | 92,853 | The same in the one-flush order, with external data |
| `orphans` | 1,496 | 48,621 | A truncate that goes on, two files and a directory without names |
| `groups` | 2,102 | 76,465 | Three groups: at rest; one transaction to install and a damaged newest one to discard; fresh |
| `sparse-trees` | 817 | 9,298 | Leaves with one record, nodes with one child, gaps between separators, a mapping past the end, every type of inode |
| `symlinks` | 817 | 25,383 | Targets of 1, 112, 113 and 4,095 bytes, a long one with two names, and one that waits for its removal, with `DATA_CHECK` |

`NAME.gold` stores the geometry and the bytes that are not zero. `NAME.sha256` is the
digest of the full image. `NAME.txt` is the expected output of `astrafs check --data`.
All 33 files take **671,712 bytes**, for images of 44.0 MB. Git packs them to about 60
KB.

- `golden::*` builds each image again and compares every byte and the digest. It
  runs the checker with data, recovers a copy, checks again, and compares the counts:
  what the checker predicted without a write is what recovery makes. The independent
  [raw-block reader](../platform/simulator/tests/format2_names/world.rs) accepts the
  images at rest.
- `golden_reports` compares the output of the real command with `NAME.txt`.
- [format2_golden.py](../tools/format2_golden.py) unpacks the images with code of its own and checks
  SHA-256, both headers and the CRC32C of each valid tail. CI runs it.

A change of the format changes them. `ASTRAFS_GOLDEN_WRITE=1` writes the images with
`--test format2_fsck golden::` and then the reports with `--test format2_check`. Review
the difference of the reports before a commit.

## Agreement with the raw-block reader

The tests of names, files and orphans read each image at rest with the raw-block reader.
They now run the checker on the same image. It must find nothing, and must count the
same inodes, directories, entries, orphans, mappings and owned blocks. That covers the
crash results of these suites too.

The other direction is random damage. `random_damage_*` changes one or two places in a
golden image and seals the blocks. If the checker finds nothing wrong, the raw-block
reader must accept the volume after recovery. If only summaries are wrong, their repair
must give a clean volume and change nothing else.

| Result | Images of 4,000 |
| --- | --- |
| `clean` | 889 |
| `replay_required` | 901 |
| `degraded` | 321 |
| `replay_required_degraded` | 154 |
| `corrupt` | 1,735 |

Many changes hit old blocks of the ring or bytes with no rule, such as times, so a clean
result is expected for them. The reader accepted all 1,790 clean ones. These are bounded
random runs and no proof.

The fuzz target [`format2_fsck`](../fuzz/fuzz_targets/format2_fsck.rs) makes up to four
such changes and one raw block from the input, asserts the same, and repeats each check
with little memory. It runs in CI in a job of its own.

## Stack ceilings

`stack_use` measures how much stack the operations take. In a release build it fails
above these values. CI runs it on x86-64 in a step of its own.

| Release build | Limit | Measured, Rust 1.97 and 1.101 |
| --- | ---: | ---: |
| Names | 4,096 bytes, and 4 KiB in the older harness | 3,978 to 4,032 |
| Files | 14,224 bytes | 13,446 to 13,491 |
| Orphans and reclamation | 14,656 bytes | 14,157 to 14,355 |
| Check and summary repair | 13,952 bytes | 13,824 to 13,869 |

[KCORE1a](kcore1.md#stack) lowered the second and third a little, from at most 14,166 and 14,598, and left the limits. It has
byte-level limits for names, lookups, commits, checkpoints and recovery. [KCORE1d](kcore1.md#kcore1d-paths-and-names-in-little-stack) brought
names from 15 KiB to these 4, and files and orphans to about 7,500 bytes. Their limits stay until their own step.

Until AFS-POSIX1 all four were in whole KiB, and a value just below 14 KiB passed or failed
[by chance](posix1.md#costs). The older harness for names still is. There the result was the same at every start of the stack that was tried.

The limits stop growth. They do not make the operations fit into a kernel stack: that is
[AFS-KCORE1](TODO.md). The measurement
depends on the compiler. A new stable toolchain can fail the step without a change here.
Measure the old code with it before you raise a limit. There were lower limits for i686
until [64-bit became a requirement](format1.md#64-bit-targets-only).

## Costs of the mirrored tails

The [journal change](format2-journal.md) that this milestone rests on keeps commits as they were. A
checkpoint writes 8 KiB more. A recovery reads the whole ring, and writes one tail copy
and flushes once more only when a copy is lost.

## Limits

- Offline and read-only. No online check, no mount and no background scrub.
- The state is judged, not its history. A check cannot say that an acknowledged
  transaction is missing, and it cannot authenticate an image.
- File data has a check only with digests. In a volume without them, `--data` has nothing
  to compare.
- Extended attributes, quotas, owners and modes are not in the format yet. A volume with
  a feature that this code does not know is `unsupported`, and leaks are not judged
  there.
- All results are simulator runs and image files. No device and no timing.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked`, without optimization | 804 passed, 0 failed, 36 ignored. The ignored tests need `/dev/fuse`, host tools, a large disposable image or a long model search |
| Format 2 in release: codecs, journal, trees, names, files, orphans, check | 80, 79, 90, 75, 112, 60 and 36 passed |
| The same on i686 | The same numbers passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 73 dumped blocks, and of the eleven golden images | Pass |
| All 20 fuzz targets, 4,096 runs with the CI flags | Pass |
| `format2_orphans` and `format2_files` with the seeds 116 to 119, `format2_fsck` and `format2_tree_walk` with 116 to 118, 4,096 runs each | Pass |
| Relative links in `doc/`, `git diff --check` | Pass |

**Not run locally:** the mounted, PERF and READ1 jobs, which this change does not touch, and
the real `fsck` dispatcher with the helpers, which CI runs. The workspace step takes 343 s with the
`opt-level` of CI, build included. No existing workload changed.
