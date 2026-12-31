# AFS-META2c.3 · File contents and mappings

**Third part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** Regular files of one group now have contents. Their blocks,
extent trees and inodes change through the [allocator](format2-trees.md), the
[tree engine](format2-namespace.md#changing-a-tree) and [journal
5](format2-journal.md) of the parts before. Everything runs in the simulator.
No mount, CLI, probe or default uses it, and the layout is unchanged.

**Limits first.** A truncate that needs more than one transaction was refused in this
part, and so was the last unlink of a file with blocks. [META2c.4](format2-orphans.md)
adds both. Where this page says `Steps`, the truncate now goes on in more transactions,
and the count that led to it is the same. [META2c.5](format2-fsck.md) adds an offline
check. There is no mount, no background writeback and no operation across groups. NOCOW,
hybrid data images, snapshots, reflinks and delayed allocation are not part of this. The
[Q6 and Q7 outcomes](format2-journal.md#journal-damage) apply unchanged. The figures
below are older than the [tail change of 2026-12-25](q6-q7-outcome.md): a checkpoint now
writes two blocks more, and a commit the same. META1, META2, the rest of META2c, the
default commit order and the freeze stay open. The results are bounded simulator runs,
not a proof. Nothing was timed.

## Code

The modules are `no_std`, forbid unsafe code and allocate nothing.

| Path | Contents |
| --- | --- |
| [files.rs](../core/src/format2/files.rs) | `Files`: `read`, `map`, `write`, `preallocate`, `zero`, `punch`, `truncate` |
| [query.rs](../core/src/format2/query.rs) | The mapping query, reads with digest checks, `OpenFile` with the mapping sequence, `FileData` with the new blocks of a plan |
| [alloc.rs](../core/src/format2/alloc.rs) | New: evidence for data in existing unwritten blocks, records of moved extents, a check for blocks that an open plan has taken from a live tree |
| [tree.rs](../core/src/format2/tree.rs) | New: limited cursors, a step back to an earlier item, claims for inline items |

## Operations

A call on a range does one **chunk** in the caller's plan: as much from the
start of the range as the budget, the plan's memory and the free space allow. It
returns the bytes done, and the caller repeats it for the rest.

| Range | Write | Preallocate | Zero | Punch |
| --- | --- | --- | --- | --- |
| Hole | New blocks | New blocks, unwritten | New blocks, unwritten | Stays |
| Unwritten | The same blocks | Stays | Stays | Freed |
| Written before | New blocks, the old ones are released | Stays | New unwritten blocks | Freed |
| Written by this plan | The same blocks | Stays | The same blocks, unwritten | Freed, usable at once |
| Written, only a part of the block | Copy on write with the rest kept | Stays | Copy on write with zeros | Copy on write with zeros |

- **Generations.** New written blocks get the transaction's sequence twice. A
  conversion keeps the allocation generation and sets the data generation.
  Unwritten blocks have data generation 0. Parts of a split item keep both.
- **Bytes past the size** never reach a reader. Each new version of a block has
  zeros there. A shorter size leaves the old bytes in the last block, because
  the size hides them. An operation that makes the file longer rewrites that block
  with zeros past the old size, in the same transaction and before anything behind
  it. A preallocation that starts earlier does so only when it gets there. If it
  ends before, the block stays as it is.
- **Size and times.** The size grows to the end of each chunk, unless the
  caller keeps it. A change sets the modification and change time and adds one
  to the change counter. A call that changes nothing leaves the inode and the
  plan as they were. That includes a truncate to the present size, unless it
  frees blocks beyond it, or attributes come with it: [`truncate_with`](posix1.md#changes-of-attributes)
  puts both into the first transaction.
- **Reads** give zeros for holes and unwritten blocks without a device read.
  With integrity each written block is checked against its digest before its
  bytes reach the caller. `read` returns the good bytes before a bad block, and the
  next call returns the error. `read_whole` returns the error at once, so a short
  result is always the end of the file. The [Linux
  mount](format2-mount.md#corrections-after-the-merge) needs that. Both read the
  same blocks.

**A step** changes one item, one hole, or the items of one leaf that go. It
first checks and reserves everything: the images, the blocks, the slots for
released and converted extents, the pages, the old bytes it keeps, and the exact
number of new tree blocks. A refusal up to there undoes the step. A failure
after the first change leaves the plan `Unfinished`, and only an abort follows.

**A short call has done a prefix.** If a refusal comes after some steps, the chunk
ends there and the call returns the bytes done. The refusal itself is not reported.

- The result is that of a call for these bytes alone: the same contents, blocks,
  generations, size, times, counters, releases, images and data pages. If the prefix
  changes nothing, nothing at all has changed.
- A call for the rest starts afresh. It may succeed if the shortage or the failed read
  is gone, and it may meet another refusal. Nothing promises the same one.
- An item that passes the end of its leaf is cut only at the start of a call. If one
  comes up later, the chunk ends before it, because a cut for bytes that are then
  refused could not be undone.

**A refusal with nothing done leaves no trace.** Two kinds of steps only prepare
a call: clearing the last block before the file grows, and cutting an item at the
end of its leaf's keys. They change nothing that the caller asked for. If the
call is refused before its first other step, it undoes them. The inode, the
mapping, allocations, releases, images, data pages, times, the change counter, the
mapping sequence and the promises are then as before, and so is every earlier
operation of the plan.

- Until the first other step, each older image and the one data page that a
  preparation changes are copied into the last pages of the operation's own
  promise. That needs no more memory, because the promise has a page for each image
  that the operation may change.
- A preparation takes no block out of the tree. So a sparse leaf stays for a later
  change of it.
- **The same call can succeed later**, once the shortage or the failed read is gone.
  The error is that of the refused step. Its numbers say what that step missed.
- A failure inside a change still ends in `Unfinished`, also in a preparation. After
  real progress a failed update of the inode does too.
- A call that returns a number has done exactly these bytes from the start of the
  range, and the size and times say the same.

**Data set.** `FileData` holds the plan's new blocks, one page each. Later steps
of the plan change or remove them there, so that the commit gets exactly the
blocks that the last mappings name as new. The writer compares both again and
refuses any difference.

| Error | Linux |
| --- | --- |
| `Range`, `NotRegular` | `EINVAL` |
| `TooLarge` | `EFBIG` |
| `Damaged`, `Unread` | `EIO`, for this block. The group goes on |
| `Pending` | None. The caller lets the [reclaimer](format2-orphans.md#operations-and-transactions) go on and tries again. It takes the place of `Steps` |
| `Chunk` | `EIO`, [decided 2026-12-25](format1.md#decisions-of-2026-12-25) for the mount of META2c.7 |
| `Inode` | As for [names](format2-namespace.md#operations) |

**What the numbers of a refusal mean**

| Error | When | Numbers |
| --- | --- | --- |
| `Steps`, until META2c.4 | A truncate passes 32 leaves or 128 bitmap blocks | Lower bounds. The count ends as soon as one passes its limit, so that one is 33 or 129 and the other is what was counted up to there |
| `Chunk` | The first step of a chunk and its preparations could pass 98 images, 32 leaves or 48 bitmap blocks | Upper bounds: what the preparations had changed, exactly, and the worst case of the next step |
| `Records` for release slots of a truncate | The plan's table is too small | Exact |
| Other `Resource`, `NoSpace` and `Images` | The step that was refused | What this step asked for, not what the whole call would need |

All are taken before the undo. Until the second review of PR #49 the case of `Chunk` was
reported as `Images` with the limit of the restored plan, such as "needed 1, limit 0".

## Forms of the mapping

| Form | Condition |
| --- | --- |
| Empty | No item |
| In the inode | At most two items in 112 bytes. With digests that is one item of up to 9 blocks or two of up to 4 blocks together. Unwritten items have no digests |
| Tree | Everything else, up to 8 levels |

Each change ends in the smallest form that fits. A tree returns to the inode
when its only leaf fits there, also right after it has lost its upper levels.
Then the leaf is freed in the same transaction. Splits, merges and new roots are
those of the common engine. A new item joins its neighbor on disk if both are
adjacent in the file and on the device, have the same state and both
generations, and stay within 64 blocks with digests or 2^21 without.

Items of other writers may end behind the first key of the next leaf. Before
a write, a preallocation or zeros change such an item, it is cut at that key and its
rest goes into the next leaf. A punch needs the cut only if the step leaves a rest
that starts at that key or behind it. What counts is where the **step** ends. A step
frees blocks of one bitmap block, so it can end inside an item although the call goes on.

## Ownership

The allocator still accepts file data only for blocks that the plan has
allocated, with one addition: a conversion takes a claim on an existing unwritten
extent. The blocks must be set in the bitmap, not released, and not allocated or
claimed by any plan. An arbitrary existing block stays forbidden.

**The committed state decides.** Until the commit is durable, a crash brings the
committed mapping back. A block that it calls written must therefore keep its bytes,
whatever the plan says about it. The claim alone does not show that when it comes
from the plan's view.

- A claim from the committed state, or from a tree and a path that the plan has not
  changed, is the committed item. That costs no read.
- For any other claim the committed item of the same inode is looked up. For each
  block it must be unwritten, have the same allocation generation, and map that same
  physical block at the claim's logical block, or where the plan's record of a moved
  extent says. The inode's generation is compared too.
- One committed item can back only a part of a claim, for example after the plan has
  joined two. A write then converts that part and goes on with the next one. The
  public `convert_extent` checks every part before it records any.
- If the evidence is missing, the answer is `PlanError::Data` and only the plan is at
  fault. A failed check inside the committed state stops the group. A failed read
  does neither, and the call can be repeated.
- Blocks that the plan has allocated are no conversions. They need the plan's own
  allocation record. The generation in an item is not enough.

**Evidence belongs to one mapping.** The plan keeps what it has found, so that blocks
which it writes, zeroes and writes again are looked up once. An entry names the
blocks and also the inode with its generation, the allocation generation and the
committed logical block. It backs only an item that agrees in all of them, where the
record of a moved extent counts as the committed place. Any other item is looked up
like a new one and refused if the committed state does not back it. Parts of an entry
count, and a claim over several entries is taken piece by piece.

This holds for every change in place: the first write of unwritten blocks, a further
write to blocks of this plan, and zeros over them. The second and third also change or
drop pages of the plan's data, so an item that only calls itself written by this plan
could damage another file's new contents.

**The commit looks once more.** The public staging calls can change a mapping after
the last operation has checked it. So the commit holds every file mapping in the plan's
images against the plan's own tables, before it seals the plan and before any write or flush:

| A block that a staged mapping names | What the mapping must say |
| --- | --- |
| Allocated by this plan for data | New allocation. Unwritten, or with contents of this plan |
| Allocated by this plan for a tree, staged as an image, or released | Not allowed |
| Converted by this plan | What the evidence says: inode, its generation, allocation generation and committed logical block, with recorded moves. Unwritten, or with contents of this plan |
| Any other | No new allocation and no contents of this plan |

- No two staged mappings may name one block that the plan has allocated or converted,
  whether they are written or not.
- A contradiction is refused as `PlanError::Data` with the block. The plan stays open, so it can
  be corrected or dropped, and the group goes on.
- It covers all blocks of an item. Parts, joined items and items over several entries are
  checked piece by piece. Entries that no mapping uses any more are no mistake.
- A plan that waits for a checkpoint is sealed and has passed. It is not checked again.

**A file gives back only file data.** New data that a punch or a truncate frees is free
again at once: its reservation and its bits go. The mapping says which blocks, so a wrong
one could name something else. The rules are therefore the same as at the commit:

- Every block of the range must be one that this plan has allocated for data, in one run or
  in several. A new tree block, a free or old block and a block of another plan do not count.
- The whole range is checked before any reservation or bit changes. A step does it before
  its first change, and a truncate does it for all its leaves before the first step. The
  cancellation itself checks once more.
- The refusal is `PlanError::Data` with the first such block. The plan stays open and
  unchanged, so it can be corrected. The commit still refuses the mapping while it is there.
- In the same way a tree gives back only what the plan has allocated for a tree. New
  file data at the place of a tree block is refused as `PlanError::Home`. The public calls
  cannot create that state, so this is a guard.
- One new block in two items of the file is found when it is given back the second time. That is in the
  middle of a step, so the plan ends as `Unfinished` and can only be dropped. The group goes on.

An operation cannot leave this to the commit. Once a tree block has lost its reservation
and no file names it any more, the plan's tables have nothing left that contradicts.

**What this proves, and what not.** Everything above follows from the plan's tables and its
own images. The commit reads nothing for it, so these stay open:

| Not noticed at the commit | Belongs to |
| --- | --- |
| A mapping outside the plan's images names a block that the plan releases, or shares one with a staged mapping | [META2c.5](format2-fsck.md) |
| Two mappings from before the plan name one old block, also if both are staged and the plan does not touch that block | META2c.5 |
| An old mapping that the plan never converted gets another place, allocation or state by hand | META2c.5. The old contents of the block are not touched |
| A block that the plan has allocated for data and no mapping names. It is lost, not shared | META2c.5. The check could count it, but plans that only allocate are legal today |
| The bitmap calls a block free that an old mapping names | [Judged](format2-trees.md#source-of-a-failed-check) when a claim uses it |

**Cost.** No device read and no new memory: the bits lie in a block of the allocator that is
free at that time. Each staged image is parsed once, and those with new or converted
blocks once more for every 32,768 blocks (128 MiB) that the plan has allocated or converted.
Each item is taken in parts, and each part is searched in the plan's tables from the first
entry on. So the work grows with the square of the number of records. See the [bound and the
measurements](#work-of-the-check-at-the-commit).

**A new contradiction.** If the bitmap wrongly calls a mapped block free, a plan
can allocate it before anything looks at the mapping. A claim on that block
from before the plan now counts as a contradiction with the bitmap and is judged
like the others. Until now it was reported as a mistake of the caller.

### Owners of moved extents

A failed check of the bitmap asks the committed state [who owns the
block](format2-trees.md#source-of-a-failed-check). That search starts from the
logical block. It fails when the plan has moved the extent to another one, which
PR #47 recorded. `relocate_extent` closes this. The plan keeps one record per
moved extent: physical start, length and the committed logical block. It is
keyed by physical blocks, so splits, joins, parts and changes of the form do not
matter. A block that moves twice keeps its first record. The table is the
caller's, and a full one refuses before the move.

A record only says where to look. The search reads the committed inode and one
path, or two if the place is in a gap, and compares the item it finds with the
block. So a wrong record cannot blame the group, and a mistake that only the plan
has stays with the plan. No search reads a whole file or tree.

No operation here moves an extent inside its file. Hand-built plans test the
records. **Limit:** a caller that moves an extent without a record gets the old
behavior: the plan is blamed and the group goes on.

### Block count of an inode

An inode's block count is the sum of its items and tree blocks. A change adds and
takes away what it changes, so an older mistake stays. While the mapping is a tree,
only a scan could show it. When the mapping comes back into the inode or becomes
empty, the exact count is known. Every change of the mapping now ends with the check
that the next lookup makes: the exact count for an inode without a tree, and at least
one block per level and one mapped block for a tree. So no operation publishes a
record that the next lookup rejects.

A failed check is judged like the others. The committed inode is [recounted within 24
blocks](format2-namespace.md#operations). If its count is wrong there, the group
stops. If it is right, or the mapping is too large to tell, only the plan is at fault.
A plan without edits by hand keeps the count in step, so there the committed state is
wrong at once. **Limit:** a wrong count in a
tree that stays a tree is not noticed as long as it passes the minimum. The full
recount is [META2c.5](format2-fsck.md).

## Mapping query

`map` follows [the contract](format1.md#mapping-query). An answer spans items
that are adjacent in the file and on the device and share a state, whatever
their generations and wherever a leaf ends.

- It visits at most 17 leaves of the mapping, the first one included. Then it
  returns what it has, and the next query starts at `offset + length`.
- `offset` can lie before the requested byte. The item that covers it may begin
  leaves earlier, behind separators that lie below the first keys. One step back
  finds it, with the predecessor search of META2c.1. The leaf before that step
  counts too.
- The answer is not cut to the requested length. The caller may do that.
- `Read` ends at the size with `Eof`. `Write`, `Zero` and `Report` show the
  mapping up to the largest file size, so blocks allocated beyond the size are
  visible.
- `Write` reserves nothing. The write itself chooses the blocks in its plan.

**Sequence.** `OpenFile` holds a 64-bit number in memory. Nothing stores it.

- **A view.** An answer comes from the committed state or from one plan, and
  `Mapping::plan` says which. It is valid only there. The number alone does not
  separate the two: while a plan has changed the file, both views are current under
  one number and can name different blocks. So `is_current` takes the view as well.
  Readers use the committed state, and only the plan's own work uses the plan's.
  Every plan has its own number, so an answer never passes to a later plan. The
  public staging calls of the allocator know no `OpenFile`. Their callers drop
  the answers themselves.
- Every change of the mapping, the size or a file block in a plan gives a new
  number. So does the end of that plan, by commit or abort, when the caller calls
  `settle`.
- An answer is valid while its number is the present one. The caller compares
  and uses it under the same lock of the inode that changes take. The `&mut` of
  each changing call asks for that lock.
- One `OpenFile` has to live as long as any cached answer about the inode. A new
  one starts at 0 and cannot judge old answers.

## Budgets

`h` is the number of levels, at most 8. The limits are unchanged. Before each step
the chunk takes what it has touched so far and adds the worst case of the step. If a
limit could be passed, the chunk ends.

**What counts as touched.** The plan marks each image that the operation changes,
also one that an earlier operation has staged. A mapping leaf that leaves the tree
has no image any more, so it is counted on its own. The count starts anew with each
call. Until the review of PR #49 the chunk counted only the staged images that were
new since its start, so 40 retired leaves counted as none.

| Step | Tree blocks with an image | Leaves | Bitmap blocks |
| --- | ---: | ---: | ---: |
| Growth: each block of the path splits, new root | `2h + 1` | 2 | `h + 1` for new blocks, 2 for the old and the new run |
| Removal: a neighbor on each level below the root changes, one block goes on each | `2h - 1` | 2 | `2h - 1` for freed blocks, 2 for the run |
| Cut of an item at its leaf's end, two paths | `2h + 2` | 3 | `h + 1` |

- One inode leaf is added to each. With it growth needs `3h + 5` images and removal
  `4h + 1`. Removal needs the most bitmap blocks, `2h + 1`.
- **Removal.** The leaf merges with or takes from a neighbor, or goes. Each level
  above can do the same. That frees at most one block per level below the root. If the
  root is left with one child, it gives way, and with it a chain of nodes with one
  child each and in the end the last leaf. A level cannot lose a block both ways, except
  the ones that the chain passes. In all it is at most `h - 1` merged blocks and `h` of
  the chain: `2h - 1`. A freed block itself needs no image.
- **The two leaves** are the one that goes or changes and the neighbor that takes over
  its items. A leaf that is read and left alone does not count.
- **Slots for releases.** A step needs one for the file's blocks and one for each freed
  tree block, `2h` in all, and the table is checked for that before each step.
- The old run is cut at the end of its bitmap block, and a new run never crosses one. So
  a step changes at most two bitmap blocks for file data. A punch adds one more bitmap
  block with each further item, and stops when the budget ends.
- **A cut** needs three leaves, one more than any other step. A chunk makes one only
  before its first other step, and only with room for all three. The items behind an
  earlier part of the range are for the next call, which cuts first.
- **The first step fits** in trees of up to 7 levels, together with the cleared tail and
  two cuts before it. With 8 there is [one exception](#the-largest-first-step).
- A chunk can end up to one worst case below a limit. The measured loss is one leaf and
  two or three bitmap blocks in trees of two levels.

| Limit per chunk | Documented | Largest measured in the blocks |
| --- | ---: | ---: |
| Images | 98 | 55 |
| Mapping leaves | 32 | 31 |
| Bitmap blocks | 48 | 46 |
| New data blocks, `DATA_CHECK` | 256 per transaction | 256 |

Planted trees with [the largest first step](#the-largest-first-step) come closer to the
images: 67 at 6 levels and 79 at 7, by the count of the plan.

**Truncate** is one step and counts everything before its first change. It goes from
leaf to leaf and merges nothing, so a survey can follow it exactly:

- The survey walks from the cut to the end once, and one more path leads to the last
  item that stays.
- For each block right of that path it counts the release, the bitmap block and, for a
  leaf, the leaf. Blocks on the path stay.
- A root with one child gives way, during the truncate if nothing stays, else at its end.
  Then a leaf that the inode can hold goes too. It counts even if the cut left it alone.
- It counts release slots in the order in which the blocks go. File runs and tree blocks
  alternate, so adjacent file runs of two leaves need two slots, not one.
- A right edge that becomes sparse [stays sparse](#sparse-right-edge).

| Limit of a truncate | Documented | Bound of the survey |
| --- | ---: | --- |
| Mapping leaves | 32 | Counted, 32 pass and 33 give `Steps` |
| Bitmap blocks | 128 | Counted, with those of [an orphan record that goes](format2-fix3.md#f5-the-bitmap-blocks-of-the-last-removals). 128 pass and 129 give `Steps` |
| Images | 195 | 128 bitmap blocks, the path of at most 8 blocks that stays and one inode leaf: 137 |

### Sparse right edge

After a truncate the last leaf and the nodes above it can have as little as one item or
child each. This is legal and approved. Exact counts before the first change matter more
than an immediate merge.

- Every block except the root keeps at least one entry. Keys, inherited ranges and the
  height stay valid, as after any other change.
- The next change of the leaf that is no truncate merges it, if another leaf hangs under the
  same parent. Without one it stays as it is, also over many changes. When it is empty, it goes
  with all nodes above it that have no other child.
- **For META2c.5:** FSCK must accept any occupancy down to one entry, and nodes with one
  child below the root. Low occupancy is a statistic, not a defect.
- **For [AFS-SOAK1](TODO.md):** what this costs in space and extra tree blocks over a long
  time, with files that are cut and extended again, is not measured.

A caller can punch the range in chunks first and truncate then. Tree blocks that go are
not logged.

**Steps.** A call takes at most 1,024 steps, whatever they are for: items, cuts and the last
block of the file. A preallocation that grows the file works before that block, on it and
behind it with the one allowance. If the steps end before that block, it and the size stay as
they are for the next call.

### The largest first step

A write behind the end of the file can need two preparations with a cut each. If the
last block of the file and the place of the write both lie in items that pass the end of
their leaves, the call changes, before the step that was asked for:

| Before the last step, 8 levels | Images |
| --- | ---: |
| The root | 1 |
| First cut: its leaf, the path to the next leaf below the root, a split on each of these 7 levels, their bitmap blocks | 1 + 7 + 7 + 7 |
| Tail: the rest of the path to its leaf, a split on each of the 7 levels, their bitmap blocks, those of the old and the new run | 6 + 7 + 7 + 2 |
| Second cut: as the first | 1 + 7 + 7 + 7 |
| Together | 67 |

The three paths share only the root, which cannot split at 8 levels. The last step then
needs up to 32 images, `4h - 2` for a removal and 2 for file data, and the inode leaf one
more. That makes 100 of 98 allowed.

- With 7 levels a full root splits as well, but each path is one level shorter: 62 images
  before the last step and 95 in all. With fewer levels it is less.
- So a refusal takes all of this at once: 8 levels, two such items, full blocks on all 7
  levels of all three paths, and at least 22 different bitmap blocks for the 21 new tree
  blocks, the old data block and the new one. One split less saves two images, and then the
  step fits. With free space in one piece the same tree needs
  58 images in all, the last step included.
- The other limits hold. The same case needs 9 of 32 leaves and 40 of 48 bitmap blocks.
- A punch, or a change that does not start behind the end of the file, has one cut at most
  before its first step and always fits.
- AstraFS makes no items that pass the end of their leaves. The case needs another writer.

The call then ends with `Chunk`, before any read or write of file data for the last step.
It leaves no trace, issues no write and no flush, and the plan goes on.

**What survives an interruption.** Each chunk is atomic with its plan. After a
crash the file has the chunks of the committed transactions, in order: a prefix
of the range from its start, with the size and times of the last one. A block is
never half old. A caller that needs more has to put the chunks into one plan,
as far as 250 images and the data limit allow.

## Memory

| Memory | Bytes on a 64-bit target |
| --- | --- |
| `FileWork`, from the caller | 81,712: the 77,824 of names, and 3,888 for up to four items with their digests and the survey of a truncate. 83,480 since [KCORE1d](kcore1.md#who-owns-what) |
| Copies for the undo | None of their own. They use the operation's promised images |
| `FileData`, from the caller | One page and 16 bytes for each new block of the plan. Fewer give shorter chunks |
| `OpenFile` | 32 |
| Plan | 496, before the corrections 432 |
| Entries for converted extents, one per conversion | 56 each, before the second review 16. They name the mapping, not only the blocks |
| Records of moved extents | 24 each |
| Stack of any operation, query and read in the crash cases, release build | 14 KiB in steps of 1 KiB, 12 KiB on i686, measured as [before](format2-namespace.md#memory) |

Nothing depends on the size of the file, its number of items or the volume.

## Tests

[format2_files.rs](../platform/simulator/tests/format2_files.rs) has 112 tests,
and [relocate.rs](../platform/simulator/tests/format2_trees/relocate.rs) 5. They run in
three modes: two flushes without digests, two flushes with digests, and the
data-check order with digests.

**Independent parts.** The [model](../platform/simulator/tests/format2_files/model.rs)
knows only blocks. For each it holds the bytes, whether they are written, both
generations and the place on the device, and derives them from the operation
alone. The [checker](../platform/simulator/tests/format2_names/world.rs) parses the raw
blocks with its own code and its own XXH64. It recomputes all file bytes,
digests, mapping items, block counts, owners and the bitmap. Free blocks hold a
known pattern, so any use of them shows.

| Requirement | Tests |
| --- | --- |
| A. Inline to tree by copy on write, and back | `a_inline_to_tree_by_copy_on_write` |
| B. Unwritten conversion over old bytes | `b_unwritten_conversion` |
| C. One write over all three states | `c_mixed_range` |
| D. Offsets beyond 4 GiB up to the largest size | `d_sparse_large_file` |
| E. Queries over more than 17 leaves | `e_query_*`, five tests |
| Forms, 64-block items, 2^21-block items | [forms](../platform/simulator/tests/format2_files/forms.rs) |
| Generated operations against the model | `single_operations_*`, `several_operations_in_one_plan` |
| Trees of any legal shape and height | `trees_of_any_legal_shape_*` |
| Budgets, near-full groups | [limits](../platform/simulator/tests/format2_files/limits.rs) |
| Each resource, competing and stale plans, exact data set | [refusals](../platform/simulator/tests/format2_files/refusals.rs) |
| Damage and failed reads, in metadata and in file blocks | [damage](../platform/simulator/tests/format2_files/damage.rs) |
| Moved extents | [relocate](../platform/simulator/tests/format2_trees/relocate.rs) |
| Power loss, device errors, lost flushes, decision table | [crash](../platform/simulator/tests/format2_files/crash.rs) |
| In-place writes only over committed unwritten blocks | [evidence](../platform/simulator/tests/format2_files/evidence.rs), five tests on conversions |
| Exact block count when a mapping returns to the inode, least count of a tree | `a_wrong_count_*`, `a_tree_keeps_its_least_count` |
| Refusals with nothing done leave no trace | [bounds](../platform/simulator/tests/format2_files/bounds.rs): `*_leave_no_trace`, four tests |
| Release slots of a truncate | `a_truncate_counts_its_release_slots`, `truncates_of_any_tree_count_exactly` |
| Leaves and bitmap blocks of a chunk | `retired_leaves_count_against_the_chunk`, `chunks_end_at_their_limits`, `leaves_of_earlier_operations_count_again`, `the_plan_counts_all_that_changes` |
| Leaves and bitmap blocks of a truncate | `a_truncate_counts_every_leaf_and_bitmap_block` |
| Answers belong to their view | `answers_belong_to_their_view` |
| A cut within the leaves of a chunk, with progress to the exact file | [cuts](../platform/simulator/tests/format2_files/cuts.rs), and `the_plan_counts_all_that_changes` |
| Evidence backs only its own mapping | [reuse](../platform/simulator/tests/format2_files/reuse.rs): `another_owner_*`, `a_changed_mapping_*`, `evidence_*`, `a_full_table_*` |
| Repeated conversions, parts, joined ranges, moves, changes of the form | `repeated_conversions_*`, `a_recorded_move_keeps_the_evidence` |
| A short call equals a call for its prefix | [prefixes](../platform/simulator/tests/format2_files/prefixes.rs), five tests |
| The largest first step at 6, 7 and 8 levels, and its refusal | [heights](../platform/simulator/tests/format2_files/heights.rs): `the_largest_first_step`, `shortages_in_high_trees_leave_no_trace` |
| The commit checks the last mappings: 25 wrong edits, 12 sound ones, more than one pass, a checkpoint in between | [backing](../platform/simulator/tests/format2_files/backing.rs), five tests |
| A punch that ends at a bitmap block inside an item that passes the end of its leaf | [clips](../platform/simulator/tests/format2_files/clips.rs), eight tests |
| What lies between two punches of one plan, with a rest behind progress and one just after the cut | `a_rest_between_two_calls_stays_whole` |
| Only new file data is given back at once, whole ranges or nothing | [cancels](../platform/simulator/tests/format2_files/cancels.rs), six tests |
| One item over up to 1,024 records of its plan | [records](../platform/simulator/tests/format2_files/records.rs) |
| One allowance of steps for a call | [allowance](../platform/simulator/tests/format2_files/allowance.rs), two tests |
| Sparse right edge | `a_sparse_right_edge_is_legal_and_heals` |
| Costs, memory, stack | [costs](../platform/simulator/tests/format2_files/costs.rs) |

| Generated runs, release build | Amount |
| --- | --- |
| One operation per plan, two files | 3,000 operations in 6 runs, seeds `0x3c01` to `0x3c06`: 2,645 ended in a tree and 355 in the inode |
| Up to six operations on two files and on names in one plan, a third of the plans dropped | 900 plans with 2,071 committed operations, seeds `0x3c11` to `0x3c13` |
| Random files and operations with short tables, each against its own prefix | 454 calls, 67 of them short, seed `0x3c51` |
| Planted trees of 1 to 8 levels, ten operations each | 192 trees, 1,920 operations, seeds `0x3c31` to `0x3c33` |

The sweeps of short tables and failed reads are samples too: sizes from 0 to 11 and six
larger ones, and the first 20 reads and then every seventh. Each covers 22 cases in three
modes, 1,145 and 763 runs. The cases with an item to cut try each read, 1,257 runs in all.
The cases with a punch that a bitmap block ends do too: 24 combinations, 534 runs.

Debug builds do a quarter of the generated ones and one mode of the sweeps. Every chunk or plan is followed by a full
check of the group, all file bytes, and a walk of the mapping with each intent.

### Crash results

Seven cases, each in all three modes: inline to tree and back, two unaligned
writes into unwritten blocks, a write over all three states, a punch with reuse
of the hole, a zeroed range and growth over a partial tail, two leaf splits, and
a truncate over several leaves. Each has one to three transactions, a
checkpoint, and a recovery of the last one.

| Failure | Coverage |
| --- | --- |
| Whole blocks lost or kept | **Exhaustive** at 242 of 246 barriers. The other four use prefixes, single blocks, single gaps and random choices. 2,667 sets in all |
| Torn blocks | 16,956 states: each block at each of 7 sector boundaries, both ways, with and without the others |
| Random masks | **Sampled:** 3,392, seeds `0x3c21` to `0x3c23` |
| Device errors, first operation of each case | Each read, write and flush once, before and after its effect: 414 while planning, 18 of them after a finished part, 326 in the commit, 420 in the checkpoint |
| Failed flushes that lose part of the cache | **Sampled:** 372 random subsets, seed `0x3c24` |
| Read errors inside an operation in a plan | Each read. 160 plans stayed usable and 35 were spoiled. In 255 more calls that begin with a preparation 225 left no trace, and 30 plans were spoiled after progress or inside a change |

Recovery always gave the whole state before or after a transaction, and the
later one once acknowledged. A second recovery changed nothing.

`a_lost_file_block_follows_the_decision_table` damages a new file block after its
commit and at each flush of the following checkpoint:

| Order | Successor | Discarded | Installed with the block damaged |
| --- | --- | ---: | ---: |
| `DATA_CHECK` | No | 2 | 6 |
| `DATA_CHECK` | Yes | 0 | 8 |
| Two flushes | No | 0 | 8 |
| Two flushes | Yes | 0 | 8 |

Nothing is discarded once a floor is durable. A damaged block fails its own
reads, and a new write of the block makes the file whole.

This is a selection. [META2c.6](format2-crash.md) has the full crash matrix with real operations.

### Limits measured in the blocks

These tests compare the raw blocks of the group before and after the commit. They count
changed bitmap blocks, and leaves whose block changed or left the tree. They do not ask
the plan.

| Case | Result |
| --- | --- |
| Punch over 40 leaves of one item, few bitmap blocks, 2 and 5 levels | Chunks of 31 and 9 leaves |
| The same over 36 leaves with 8 levels | 31 and 5 leaves |
| Punch over 30 to 34 leaves | One chunk up to 31, then two. At most 31 leaves |
| Leaves that an earlier operation of the plan has staged | They count again. The chunk ends |
| Punch or overwrite over 43 to 49 bitmap blocks | At most 46 bitmap blocks and 48 images per chunk |
| Truncate of 31 leaves, a first leaf with one item stays and goes into the inode | 32 leaves pass. 32 leaves of suffix give `Steps` |
| The same, first leaf keeps three items | 32 leaves of suffix pass, 33 give `Steps` |
| Truncate over 125, 126 and 127 bitmap blocks of data, one-item first leaf in its own bitmap block | 127 and 128 bitmap blocks pass, 129 give `Steps` |
| The same, first leaf keeps three items | 126, 127 and 128 data blocks: 127 and 128 pass, 129 give `Steps` |

Release slots, exact in all three modes. One slot less is refused with nothing changed,
and the plan goes on:

| Truncate | Slots |
| --- | ---: |
| Ten leaves with adjacent data, to zero | 21 |
| The same cases with more levels, a rest in the inode, a chain of only children, fragments, and earlier operations of the plan | 2 to 49, eight cases |
| 240 planted trees of 1 to 8 levels at random cuts, 187 behind other operations of the plan | The slots used are the least that pass |

### Attribution

`damage_is_found_behind_the_changes_of_a_plan` clears the bitmap bits of mapped
blocks. Then a plan promotes, contracts, splits or joins the mapping and meets
the block. The group stops in all 6 cases, and with a sound bitmap the same plan
succeeds. Each of 63 reads failed once, and the next try gave the answer. The
tests of moved extents do the same for two moves, a swap, parts and a change of
the form.

This test found the contradiction [above](#ownership). The tests also found that a
write into an item which passes the end of its leaf's keys was taken for a write
into a hole, and that a chunk promised blocks anew for each run and ran out of
slots. Both were fixed before this record.

### Review of PR #49

Each finding was first tried on the unchanged core of revision `e1c070c`, with the
tests of this page. All five were valid. All counts are from the simulator.

| Finding | Result on `e1c070c` | Now |
| --- | --- | --- |
| An edit of the plan calls written blocks unwritten | A write went in place. After a power loss before the first flush the old contents were gone | `Data`. The old contents stay |
| The same for a joined item over a written block, and for a block of another file | Accepted | `Data` |
| A false allocation generation alone | Refused at the commit already | The same |
| One page, one byte at offset 4096 of a one-byte file | Refused, but the tail stayed cleared and the page used | Refused, no trace |
| Failed reads during a preparation | 204 operations undone, 51 plans lost, summed over the three modes | 225 and 30. The 30 follow progress or a change |
| Three blocks, inode count five instead of four, the last one punched | Published with a count of 3 for 2 blocks. The next lookup refused the inode | The group stops, nothing is published. A healthy file commits and recovers |
| The same count only in the plan | Published | Only the plan is refused |
| Ten leaves, 17 release slots | `Records` with 3 left and 5 needed, after changes. The plan was lost | Refused before any change. 21 slots pass |
| Punch over 40 leaves | One chunk with 40 leaves, counted as none | 31 and 9 |
| Truncate with 31 leaves and 127 bitmap blocks of data | Committed 129 bitmap blocks | `Steps` |

### Second review of PR #49

Again each finding was first tried on the unchanged core, revision `d5a6a48`, with the new
tests. The first two rows are counted in the raw blocks.

| Finding | Result on `d5a6a48` | Now |
| --- | --- | --- |
| Punch over 30 leaves and an item that passes the end of its leaf, next leaf full | One chunk changed **33** leaves of 32 allowed, in the blocks and in the plan's own count | 30 leaves, then 3 |
| The same behind 0, 1, 28, 29 and 31 leaves, a next leaf with room, writes and zeros | Within the limit | Within the limit |
| Another file names blocks that the plan has converted and zeroed | Its write went in place and was **committed**, in all three modes. Two files had one block | `Data`, the group goes on |
| The same while the first file's new bytes are staged | The write was accepted. The commit then refused the data set or a digest, and the plan was lost | `Data` at the write |
| The same file with an older or a new allocation generation, or at another place, block still unwritten | Accepted, refused at the commit | `Data` at the write |
| The same with the block written by this plan | Accepted. **Committed** without digests, refused at the commit with them | `Data` at the write |
| Repeated conversions, parts, joins, recorded moves | Worked | Work, without a second search |
| Preallocation of 16,384 bytes over a written block, a hole and one byte, two run slots | 4,096 bytes done, and the last block **rewritten** for nothing: new block, generations, times, counter and sequence | 8,192 bytes done, the last block untouched |
| Short calls in general | 418 of 3,093 calls with a short table and 340 of 1,377 with a failed read differed from their prefix, all of them preallocations | None of 749 and of 707. The sweeps have fewer sizes now, the failing cases stay |
| Progress up to an item that passes the end of its leaf, and then a refusal | The item stayed cut although its bytes were not reported: 15 of 672 such calls | None of 984 |
| A first step that does not fit, 8 levels | Refused without a trace, but as `Images` with "needed 1, limit 0", or "needed 8, limit 7" after other operations | `Chunk` with 100 images, 9 leaves, 40 bitmap blocks |

The model of the tests had the same mistake as the core: it cleared the last block by the
length that was asked for. It now goes by the bytes done. The tests of prefixes do not rely on
it. They run the reported prefix alone, from the same image and with ample memory, and compare
the whole results: the plan's images, data, releases and conversions, the inode, the mapping
sequence, and every block of the device after a power loss and after a checkpoint.

### Third review of PR #49

The new tests ran first on the unchanged core, revision `058c5b4`. All three findings were
right. 11 of the 14 new tests failed there, and so did the adapted
[claims](../platform/simulator/tests/format2_trees/claims.rs) test. The three that passed are
controls.

| Finding | Result on `058c5b4` | Now |
| --- | --- | --- |
| Punch of an item at `[40, 43)`, next leaf from 41, one block before the end of a bitmap block | The call returned one block and was **committed**. The rest at 41 lay in the left leaf. The core's next walk refused that leaf as damaged, and so did the checker, before and after a recovery | One call for all three blocks: a step cuts the item and frees the first, the next one frees the rest. After a call for the first block alone, the rest is in the right leaf |
| The same with 3 and 5 blocks, 1 to 5 of them before the boundary, separators before, at and behind the end of the step, starts inside the item and behind progress, written and unwritten, 2 and 7 levels, from the homes and the ring | 366 of 1,056 punches ended inside the item, and all 366 damaged the file | None of 1,056 |
| The same with few other items in the leaf | Hidden: the leaf was merged with the next one in the same step, which put the rest in order again | The same result, with the cut |
| Boundary at the end of the item, separator behind the end of the step, or all in one bitmap block | Right | Right, without a cut |
| A converted item with another allocation generation, place, file or inode generation as the last edit, then the commit | **Committed**, with and without digests, although these fit the edit | `Data` |
| Two conversions exchanged, a recorded move that ends elsewhere, a conversion called a new allocation or older contents | **Committed** | `Data` |
| New extents that nobody allocated, or longer than allocated, or with an old allocation | **Committed** | `Data` |
| One new or converted block in two items, at least one unwritten | **Committed**, the checker found the second owner | `Data` |
| The same with both written | Refused by the writer's data set | `Data`, before the writer |
| A block that the plan releases, or a tree block, as file data | **Committed** | `Data` |
| An item with one converted block and one without evidence | Refused, `Data` | The same |
| Preallocation over 2,048 separate blocks, end of the file in block 1,023 or 1,024 | One call took 2,047 or 2,048 blocks with one step each, and the last block of the file on top | 1,024, then the rest |
| The same with the end in block 1,025, or with the size kept | 1,024 | 1,024 |

The older test of claims had committed a leaf that named blocks which its own plan had
released. It now expects the refusal, corrects the leaf and goes on with the same plan.

### Fourth review of PR #49

The new tests ran first on the unchanged core, revision `1cdec1b`. The finding was right.
Four of the six tests in [cancels](../platform/simulator/tests/format2_files/cancels.rs)
failed there. The other two are controls.

In one plan, file 2 grew a tree with a new root block. Then file 3 got a sound-looking
unwritten mapping of that block by hand, with the new allocation generation and a right
block count.

| Question | On `1cdec1b` | Now |
| --- | --- | --- |
| Commit with the mapping still there | Refused, `Data` | The same |
| Result of a punch or truncate of file 3 | **Success** | `Data` with the tree block |
| The plan afterwards | Open | Open and unchanged |
| The block is reserved for a tree | **No** | Yes |
| Its allocation bit in the plan | **Clear** | Set |
| Its staged image, and the reference from file 2 | Both still there | Both still there |
| Commit after the operation | **Success** | Refused, `Data`. After a correction of file 3 it succeeds, with all earlier operations of the plan |
| The independent check after the commit, after a checkpoint, and after a recovery from the device alone | **Refused each time**: a reachable block is free in the bitmap | Sound each time |

- The results were the same in all 24 runs: three modes, a punch and a truncate, and the tree block
  alone, before a new data block, and behind one or two runs of new data. In the ranges the valid
  part had been given back too.
- With a tree of two levels, the root and each leaf could be given back.
- A range of new data that went on into a free block gave its valid part back and then left
  the plan `Unfinished`. Now nothing changes.
- A truncate over several leaves gave back a tree block that only its last leaf named. Now it
  refuses before the first leaf changes.

**A test that did not test.** `the_reported_punch_goes_on` described two calls and had an
assertion on what lies between them. The punch succeeds in one call, so that assertion never
ran. The test is now `the_reported_punch_takes_one_call` and says so.
`a_rest_between_two_calls_stays_whole` needs two calls: a punch that starts four blocks before the
item, whose first call ends before it because it may not cut any more, and a punch of the first block
alone, which cuts. It counts that the check between the calls has run, six times in all. Both it and the
renamed test fail on `058c5b4`, the core before the third review.

### Sensitivity

Each of these 22 faults was put into a scratch copy, one at a time, and removed
again. Every one fails at least one test:

| Fault | Failing tests, one named |
| --- | --- |
| Conversion takes a new allocation generation, or keeps the old data generation | 18 and 24, `b_unwritten_conversion` |
| Overwrite in place | 34, `a_inline_to_tree_by_copy_on_write` |
| Old blocks are not released | 30, `a_inline_to_tree_by_copy_on_write` |
| The tail is not cleared before growth, or bytes past the size are kept | 14 and 12, `d_sparse_large_file` |
| The rest of a block comes from unwritten storage | 11, `b_unwritten_conversion` |
| A conversion needs no evidence | 24, `b_unwritten_conversion` |
| A block taken from a live tree is not judged | 1, `damage_is_found_behind_the_changes_of_a_plan` |
| Records of moved extents are ignored | 4, `a_moved_extent_keeps_its_committed_owner` |
| Queries merge across a physical gap, or across states | 23 and 18, `e_query_stops_at_each_border` for the second |
| Queries do not merge | 19, `e_query_merges_across_items_and_leaves` |
| Queries have no leaf limit | 2, `e_query_limit_with_planted_leaves` |
| Queries do not look at the leaf before | 31, `e_query_through_nested_gaps` |
| Items join on disk with different generations | 15, `neighbors_join_within_one_transaction` |
| Digests are not checked | 1, `a_damaged_file_block_fails_alone` |
| The sequence stays after a change | 2, `several_operations_in_one_plan` |
| New tree blocks are not charged | 5, `a_nearly_full_group_overwrites_and_deletes` |
| Zeroed blocks stay in the data set | 3, `repeated_changes_in_one_plan` |
| Bitmap blocks are not counted | 2, `chunks_stay_within_their_budget` |
| An item from an earlier leaf is not found by a write | 8, `trees_of_any_legal_shape_plain` |

The cost and crash tests were left out of these runs. The counts are from the corrected
core, except that of the moved extents, which was not repeated.

The corrections of PR #49 were tried in the same way, with one fault for each check:

| Area | Faults | Found by |
| --- | --- | --- |
| Evidence | The plan's claim is enough. State, generation or place not compared. One item backs a whole claim. A record of a move is ignored, or backs more than its own blocks. Damage found on the way does not stop the group | All 8, by tests in [evidence](../platform/simulator/tests/format2_files/evidence.rs) |
| Undo | None at all. The new tail page stays, the old tail bytes, the older images are not restored or saved too late. A preparation merges. Copies may be overwritten by new images | All 7, by `refusals_*` |
| Block count | Not checked after a contraction, for a tree that stays, or at the end | 3 of 4 |
| Slots of a truncate | Runs always joined, tree blocks between them forgotten, last leaf, contraction, promotion or the plan's last release not counted, no check at all | All 7, by the two slot tests |
| Leaves and bitmap blocks | Retired leaves forgotten, older images or moved ones not marked, own bits not counted ahead, contracted leaf not counted, each limit too high, a truncate that merges | All 9, by tests in [bounds](../platform/simulator/tests/format2_files/bounds.rs) |
| View | The view of an answer is ignored | `answers_belong_to_their_view` |

The second review was tried in the same way, on the core of this page:

| Area | Faults | Found by |
| --- | --- | --- |
| Cuts | No check of the budget, a cut after progress in a punch or in the other changes | All 3, by `a_cut_behind_many_leaves_*` and `a_cut_is_no_part_of_a_prefix` |
| Evidence | Inode, generation, place, a recorded move or its length ignored. False new blocks accepted. No evidence for a rewrite or for zeros. A search each time. Entries of two files or places joined. A full table keeps a part | All 12, by tests in [reuse](../platform/simulator/tests/format2_files/reuse.rs) |
| Prefix | The tail first, or never cleared | Both, by `every_shortage_*` |
| Numbers | Taken after the undo, or `Steps` with the limit itself | Both |

Three more change nothing that a caller could see, and no test finds them. They are kept as
guards. The budget of a cut may say two leaves, because a cut comes first and is never near
the limit. The cleared tail may be visited once more, and a clear after progress may skip a
merge. Eight others passed at first and led to four new tests and two more cases: a cut after
progress in two places, and six of the evidence.

The third review was tried in the same way:

| Area | Faults | Found by |
| --- | --- | --- |
| Punch | The end of the call decides. A rest at the separator stays on the left. Every rest is cut | All 3, by tests in [clips](../platform/simulator/tests/format2_files/clips.rs) |
| Steps | A new allowance behind the last block. The last block is not counted | Both, by `a_preallocation_has_one_allowance` |
| Commit | No check. Released blocks, staged homes, the age of a new block, evidence, old contents or a missing allocation ignored. New or converted blocks not counted, only one pass, no pass. Checked after the seal | All 12, by tests in [backing](../platform/simulator/tests/format2_files/backing.rs), the last by `claims_belong_to_their_view` |

Two passed at first. An unneeded cut led to a new test. Converted blocks that are not counted led
to a new case: a recorded move to two places, where both items fit the evidence. A third
fault showed that a guard was needless, and it is gone.

The fourth review was tried in the same way. Seven of ten faults were found, all by tests in
[cancels](../platform/simulator/tests/format2_files/cancels.rs):

| Fault | Found |
| --- | --- |
| Any content counts as file data | Yes |
| No check before a step, or before a truncate | Yes, both |
| Only the first run, or all but the last block, is checked | Yes, both |
| Runs of any plan count | Yes |
| The cancellation checks as it goes, and nothing checks before the step | Yes |
| The cancellation checks as it goes, alone | No. The step has checked the same range |
| A tree gives back file data, or a truncate counts it as a tree block | No, neither. No public call can make a tree block of new file data |

The three that are not found are kept as guards.

One fault of the first round is not found: no count check when the mapping was in the inode before and stays
there. Each operation starts with a lookup that makes the same exact check, so the second
one cannot fail there. It is kept as a guard. Nine other faults passed at first. They led
to four new tests, three new cases and the removal of a needless copy.

## Costs

Counts from the tests, not times. The file has more than 1,000 items in 21 leaves
without digests and 25 with them. All blocks are read from the device, right after
a checkpoint. The counts are the same in the three modes, except where two numbers
stand.

| Operation | Blocks visited | Device reads | of the file | Images | New data blocks written | Device writes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB into a hole | 4 | 8 | 0 | 3 | 1 | 5 |
| 4 KiB overwrite | 4 | 8 | 0 | 3 | 1 | 5 |
| 100 bytes overwrite | 4 | 9 | 1 | 3 | 1 | 5 |
| 4 KiB conversion | 4 | 7 | 0 | 2 | 1 | 4 |
| 256 KiB overwrite | 4 | 8 | 0 | 3 | 64 | 68 |
| 256 KiB append | 4 | 8 | 0 | 3, 4 with a leaf split | 64 | 68, 69 |
| 1 MiB preallocation | 4, 5 | 8, 9 | 0 | 3, 5 with a leaf split | 0 | 4, 6 |
| 4 KiB zero | 4 | 8 | 0 | 3 | 0 | 4 |
| 4 KiB punch | 4 | 7 | 0 | 3 | 0 | 4 |
| Truncate by 256 blocks | 10 | 12 | 0 | 3 | 0 | 4 |
| Query | 3 | 4 | 0 | | | |
| Read 4 KiB | 3 | 5 | 1 | | | |
| Read 256 KiB | 3 | 68 | 64 | | | |

**The check at the commit** costs no read, so the table is unchanged. Its time was measured
once, in an instrumented copy on the build machine, release build, with an in-memory device. These
are samples and no bound:

| Commits | Time of the check |
| --- | ---: |
| 5,400 commits of the generated, budget and cost tests | Median 53 µs, 99th percentile 0.48 ms, most 1.2 ms. A fifth of the processor time of check and writer together |
| 40,000 new blocks in 3 images | 0.05 ms |
| 152 conversions in as many full leaves, 153 images | 10 ms. The writer took 6 ms for the same plan |

### Work of the check at the commit

**Correction.** Until the fourth review this page called the work at most items times entries times passes. That
is wrong. One item can lie over many records, because neighbors on the device join in the
mapping but each allocation keeps its own run. Each part starts a new search.

**Calculated bound.** One plan has `I` mapping items in `S` staged images, `C` conversions, `M`
moved extents and `F` released ones. The ledger has `R` runs, those of other open plans included. `N`
blocks are new or converted.

- The bits need `W` passes: `N / 32,768` rounded up, or none if no item names such a block.
- A part ends where its item does, or where a run, a conversion or a moved extent begins or ends.
  So one item has at most `1 + 2(R + C + M)` parts. Items that do not overlap have at
  most `P = I + 2(R + C + M)` parts together. If a wrong plan names blocks many times, the limit is
  `P = I(1 + 2(R + C + M))`.
- For one part, the search for its record looks at `R + C` entries at most. A converted part also looks for its evidence, at
  `C + 2M` more. Each pass repeats the first search, not the second.
- Each item is compared with all `F` released extents and `S` images once.

Table entries looked at, at most: `I(F + S) + P(R + 2C + 2M) + W P (R + C)`. The passes also set at most `N`
bits. All these numbers are limited by storage that the caller
gives and by the 250 images of a transaction, not by a constant.

**Measured.** [records](../platform/simulator/tests/format2_files/records.rs) builds one item over `n`
adjacent blocks with a record for each: allocated one by one, converted one by one from the end, or moved and
converted one by one from the end. An instrumented scratch copy counted. Every row has 1
item, 1 pass, `n` parts in each of the two walks, and no other mapping. The first kind has `n`
runs, the others `n` conversions, and the third also `n` moves.

| Records | New: entries | Converted: entries | Moved and converted: entries |
| ---: | ---: | ---: | ---: |
| 32 | 1,056 | 1,584 | 3,136 |
| 64 | 4,160 | 6,240 | 12,416 |
| 128 | 16,512 | 24,768 | 49,408 |
| 256 | 65,792 | 98,688 | 197,120 |
| 512 | 262,656 | 393,984 | 787,456 |
| 1,024 | 1,049,600 | 1,574,400 | 3,147,776 |

These are exactly `n(n + 1)`, `1.5 n(n + 1)` and `1.5 n(n + 1) + n(3n + 1) / 2`. Twice the records
cost four times the work.

Times of the same plans without the counters, median of 7 runs, release build, in-memory device. They are
samples and no bound:

| Records | New: check | writer | Converted: check | writer | Moved: check | writer |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 32 | 0.05 ms | 0.18 ms | 0.04 ms | 0.11 ms | 0.04 ms | 0.12 ms |
| 64 | 0.06 ms | 0.17 ms | 0.04 ms | 0.17 ms | 0.06 ms | 0.17 ms |
| 128 | 0.08 ms | 0.18 ms | 0.07 ms | 0.26 ms | 0.11 ms | 0.24 ms |
| 256 | 0.18 ms | 0.18 ms | 0.16 ms | 0.44 ms | 0.31 ms | 0.43 ms |
| 512 | 0.61 ms | 0.19 ms | 0.53 ms | 0.88 ms | 1.2 ms | 0.89 ms |
| 1,024 | 2.5 ms | 0.19 ms | 2.0 ms | 1.8 ms | 4.6 ms | 1.8 ms |

**Impact.** Up to some hundred records the check costs less than the writer or about as much. With
1,024 it takes milliseconds of processor time and can take longer than the writer. That needs a plan of many small
calls. The commit holds the group's writer for that time. The result is right in any case, so the search stays as it is
for now.

**Proposal for later performance work**, in the [checklist](TODO.md), none of it done here:

| Change | Work | Memory | Drawback |
| --- | --- | --- | --- |
| Join a new run to the last one of the same plan, content and purpose | Fewer records for small calls in a row. The worst case stays | None | The undo of an operation must also remember the length of the last run |
| Start each search at the entry after the last hit | One step for each part if records follow the file, forwards. The worst case stays | None | No help for the other direction or for random writes |
| Sort the tables in place before the check, then search by halves | `(R + C + M + P) log` instead of the product | None | The ledger mixes the runs of all open plans, and a plan can wait for a checkpoint and commit again |
| An index beside the tables | Like the sort | Grows with the records | Breaks the memory contract |

The first two are small. The sort is the only one without extra memory that removes the square.

**The check of what a file gives back** costs no read and no memory either. It searches the ledger's runs
for each run in the range, as the cancellation has always done, once or twice more. In plans with 32
to 1,024 runs of one block, a punch or truncate of all of them took 3 to 13% longer, for example 13.6 ms
instead of 12.0 ms for a punch over 1,024 runs, medians of 15.

### Other costs

The corrections of PR #49 cost reads only in the truncate: two more, for the path to the
last item that stays. All other rows are unchanged. A conversion pays for the search for
evidence once for each mapping, and only if the plan has staged the leaf that holds the item,
the anchor, or **any** leaf of the inode tree. Every completed change of any file or name
stages one, so in practice each conversion after the first operation of a plan pays, also if
that operation was on another file. The rule is coarse on purpose: a plan does not record which
inodes it has changed. The search is the walk to the committed inode and one path of the
committed tree, two if the block lies in a gap. Without it a conversion costs nothing extra.
Further writes and zeros to the same blocks find the kept evidence. In a test with a
mapping in the inode, the first conversion took 5 device reads, also after a change of
another file, and each later write or zeroing 1, as for new blocks.

A commit with data has two flushes in the two-flush order and one in the
data-check order. One without data has one flush in both. Device writes include the
descriptor.

A query over 3,000 items that are contiguous but differ in their generations
needs 4 answers over 63 leaves without digests and 5 over 69 leaves with them.

### Near-full groups

One file gets a block in every second place until a write is refused. Then 200
random blocks are overwritten, and everything is deleted.

| Mode | Free at first | Blocks written | Free then, all reserved | Overwrites done | Free after the deletion |
| --- | ---: | ---: | ---: | ---: | ---: |
| Without digests | 698 | 340 | 350 | 200 | 698 |
| With digests, both orders | 698 | 339 | 350 | 200 | 698 |
| Without digests | 1,298 | 769 | 512 | 200 | 1,298 |
| With digests, both orders | 1,298 | 766 | 512 | 200 | 1,298 |

- Fresh writes stop at the reserve. Tree growth for a fresh write may use part of
  the reserve, but did not need it here.
- Each overwrite took one new block and gave the old one back. The old block is free
  for others only after a checkpoint covers the release, so a row of overwrites
  needs checkpoints. The group asks for them.
- The shares are unchanged and stay provisional. META2c.4 has
  [measured reclamation](format2-orphans.md#near-full-groups) too.

## Fuzzing

[format2_files](../fuzz/fuzz_targets/format2_files.rs) is a new target. It starts
from 15 groups: three modes, each with an empty file and four planted trees with one
to eight levels. On a sound group the input chooses operations and offsets up to
the largest size, and the model and the checker of the tests judge each chunk.
On a damaged group it edits records, bitmap and mapping blocks and usually seals
them again. Then queries end within their bound, each answer covers its offset
and continues, and a refused operation writes nothing.

Runs of `format2_tree_walk` with other seeds found one mistake in that target, not in the
core: it can look up the name `.` and then expected the parent. The unchanged core gives
the same correct answer, the directory itself. The target now expects that.

## Points for review

1. A truncate of more than one step is refused with its counts. It does not free a
   part, because a shorter size with blocks behind it would need an orphan record.
2. Only `Read` queries end at the size.
3. An answer is not cut to the requested length, and a write intent reserves
   nothing.
4. A refusal after some progress ends the chunk and is not reported until the next
   call.
5. A truncate to the present size that frees nothing changes no time.
6. A file block that fails its digest or its read does not stop the group.
7. A mapped block that an open plan has allocated counts as damage of the
   bitmap if the claim is older than the plan.

**Approved in the review of PR #49:** 1, with a wait for META2c.4. 2, where the other
intents can show allocated ranges behind the size. 3. 4, which returns the bytes done. 5,
for a truncate that changes nothing. 6. Confirmed contradictions between the committed
state and its bitmap stop the group, as in 7.

Added by the corrections:

8. A truncate can leave its right edge [sparse](#sparse-right-edge).
9. In a tree of 8 levels a call can be [refused](#the-largest-first-step) if two items of
   another writer pass the ends of their full leaves.
10. `convert_extent` refuses what the committed state does not back, also for callers
    that build plans by hand.

**Approved in the second review of PR #49:** 8, with exact counts before occupancy. The
long-term cost is a question for AFS-SOAK1. 9, provisionally, with the limit of 98 images
unchanged. It is reviewed again before the format freeze. 10, without qualification. The
review named 7 and 8 levels for 9. Only 8 can happen.

**Decided in the third review of PR #49:**

- 8 stays approved. META2c.5 has to accept valid sparse blocks, and AFS-SOAK1 measures
  occupancy over time.
- The bound of 95 images at 7 levels is accepted, the refusal at 8 levels with 100 still
  provisionally. The limit stays at 98.
- 10 stays: conversions of plans built by hand follow the strict rules.
- A further call for an item that passes the end of its leaf is acceptable.
- The Linux error for `Chunk` belongs to META2c.7 and must be settled before the format freeze.

**Decided 2026-12-25:** `Chunk` is `EIO`, and the refusal at 8 levels
[stays](format1.md#decisions-of-2026-12-25).

**Also from the third review:**

- The owners of all blocks are for META2c.5, and less stack for AFS-KCORE1.

**Decided in the fourth review of PR #49:** the corrections of the third are accepted within their
scope, with the changed test of claims. The `core` job keeps `opt-level = 1`.

## Open

- Stack: see [KCORE1](TODO.md). A kernel build needs less than this.
- Each run in a hole takes a slot in the allocator's table until the plan ends. A
  small table shortens plans with many holes.
- META2c.5: [FSCK](format2-fsck.md), which recounts blocks and owners of whole trees.
  Done.
- [META2c.6](format2-crash.md): the full crash matrix with real operations. Done.
- Clearing of set-user-ID bits on a write belongs to the mount.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked`, debug, unoptimized | 690 passed, 0 failed, 35 ignored. The ignored tests need `/dev/fuse`, host tools or a large disposable image |
| Release: codecs, journal, trees, names, files | 77, 78, 90, 75 and 112 passed |
| i686 in release, the same | 77, 78, 90, 75 and 112 passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 71 dumped blocks | Pass |
| All 18 fuzz targets, 4,096 runs with the CI flags | Pass. `format2_tree_walk` also with seeds 116 to 118 and `format2_files` with 116 to 119 |

Not run here: the mounted, fstests and performance suites, because nothing in
their paths changed. CI runs its mounted and performance jobs. The new tests
lengthen two jobs, so the time limits of `core` and `fuzz` are 20 minutes instead of
15.

After the third review the unoptimized workspace tests took 741 and 920 seconds on two
runners, and the second `core` job was cancelled at 20 minutes. The job now builds its
development profile with `opt-level = 1`. Debug assertions and overflow checks stay on, and
no test is left out. The limit is unchanged. From now on CI has no
unoptimized run of these tests, only a local one does.
