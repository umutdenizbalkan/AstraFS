# AFS-FORMAT1 · Q6 and Q7: decision and evidence

**Decided by the owner on 2026-12-25.** This page records the policy and the
mechanism for journal damage after acknowledgement (Q6) and for the tail
fallback (Q7), and the search that had to pass before the code changed. The
[decision paper](q6-q7-decision.md) and the
[feasibility note](q6-feasibility.md) stay as they were written.

## Policy

It replaces the literal policy that no candidate of the paper met.

- **Fault scope.** One ring block or one tail block becomes garbage or returns
  to its previous durable content. At most one such fault happens between two
  completed recoveries. A recovery completes when its final tail flush
  returns. A refusal or an interrupted recovery does not count.
- **Promise.** Within that scope recovery never returns a discarded
  transaction, never leaves mixed homes, and never silently loses more than
  the newest acknowledged transaction. After a fault it may refuse with a
  typed refusal.
- **Accepted window.** The newest acknowledged transaction can be lost if its
  own descriptor or one of its images is damaged before the next commit or
  checkpoint proves it. Its bytes then equal those of an interrupted commit,
  so nothing on the device can tell the two apart. On an idle group this
  window stays open until the next commit or checkpoint, however long that is.
  META2c.7 will add a [checkpoint after 5 idle
  seconds](format1.md#decisions-of-2026-12-25).
- **Ordinary crashes** with honest flushes never cause a refusal.
- **Outside the scope** there is no guarantee. Two lost blocks at once can
  lose acknowledged history in silence.

The `DATA_CHECK` window for file data outside the ring is a separate, earlier
decision and does not change.

## Mechanism

| Part | Rule |
| --- | --- |
| **G**, gap evidence | After the scan ends, every remaining ring position is inspected. A valid descriptor there refuses if it has the selected epoch and a sequence above the newest one the scan examined, or a later epoch. A larger sequence of the current epoch at the expected position refuses too. Evidence never allows a replay across the gap |
| **M**, mirrored tails | Each tail publication goes to two blocks in the same flush. Selection takes the largest valid `k` of all four blocks. Copies of one `k` must agree. A valid `k - 1` must pass the rules for adjacent publications. Older copies are ignored |
| **H**, tail repair | After the fence, and before a floor record, a home or a final tail, recovery rewrites a missing or stale copy of the selected tail and flushes. `k` does not advance. With both copies intact there is no write and no flush |

There is no witness, no parity and no mirrored ring. A commit writes no
additional block and issues no additional flush. Hybrid images stay disabled,
because raw file content could imitate gap evidence.

G closes the middle of the ring: an intact later transaction proves that the
missing one existed. M closes the single lost tail. H is needed because an
interrupted tail flush can leave one copy. Without H, later recoveries build
on a state that a single block carries.

## Evidence before the change

The attached model `astrafs-q6-model.cpp` was read as a claim. A second model
was then written from [the specification](format1.md#commit-and-selection),
without its code: [`format2_restart_model.rs`](../platform/simulator/tests/format2_restart_model.rs).
It uses no code of the core. Small runs of it are ordinary tests. A search
visits every reachable state within its bounds.

| | Attached model | Model in the repository |
| --- | --- | --- |
| Transactions | two images each | one or two images each |
| Ring | six blocks | six to eight blocks, with wrap |
| Ring write at a cut | absent, whole or torn | the same |
| Kernel crash that keeps the cache | no | yes |
| `DATA_CHECK` | no | one external data block with two contents |
| Crash in the tail repair | yes | yes |
| Fault | garbage or previous content, one ring or tail block | the same |

### The attached model

| Rules | Faults | Ring, commits, checkpoints, crashes | States | Result |
| --- | --- | --- | ---: | --- |
| current | one | 6, 3, 2, 3 | 240,491 | 228 losses, 201 mixed homes, 58 returns |
| G+M | one | 6, 2, 0, 4 | 794,971 | 3 returns of a discarded transaction |
| G+M+H | one | 6, 2, 1, no limit | 2,931,627 | no violation |
| G+M+H | two, a completed recovery between | 6, 3, 2, 4 | 28,797,954 | no violation |
| G+M+H | none | 6, 2, 1, no limit | 36,330 | no violation |

### The model in the repository

Every run below finished. "Current" is the rule set before this decision.
`data` adds `DATA_CHECK`. Runs marked * leave kernel crashes out.

| Rules | Faults | Ring, commits, checkpoints, crashes | States | Result |
| --- | ---: | --- | ---: | --- |
| current * | 1 | 6, 3, 2, 3 | 850,071 | 484 returns, 1,520 losses, 1,262 mixed homes, 30 tails that name an unknown transaction |
| M+H * | 1 | 6, 3, 1, 3 | 1,679,637 | 3,200 losses |
| G+M | 1 | 6, 2, 0, 4 | 3,088,018 | 18 returns |
| G+M data * | 1 | 6, 2, 0, 4 | 17,963,272 | 234 returns, 864 cases of lost acknowledged data |
| G+M+H | 1 | 6, 2, 0, 4 | 1,241,658 | no violation |
| G+M+H | 1 | 6, 2, 1, no limit | 6,198,470 | no violation |
| G+M+H | 1 | 7, 4, 2, 2 | 2,338,385 | no violation |
| G+M+H * | 1 | 8, 4, 3, 2 | 2,447,994 | no violation |
| G+M+H data | 1 | 6, 2, 0, no limit | 58,245,358 | no violation |
| G+M+H data | 1 | 6, 2, 1, 3 | 7,393,954 | no violation |
| G+M+H data | 1 | 7, 3, 2, 2 | 15,876,261 | no violation |
| G+M+H | 2 | 6, 2, 1, 4 | 19,778,280 | no violation |
| G+M+H | 2 | 6, 3, 1, 3 | 22,903,954 | no violation |
| G+M+H * | 3 | 6, 3, 0, 3 | 29,981,125 | no violation |
| G+M+H | 0 | 6, 2, 1, no limit | 74,350 | no refusal |
| G+M+H | 0 | 7, 4, 2, no limit | 1,990,846 | no refusal |
| G+M+H data | 0 | 6, 3, 2, 3 | 3,743,588 | no refusal |

**False refusals without a fault: zero** in every run.

The shortest counterexample to G+M needs four crashes: a commit is cut and
discarded, the next commit reuses the number and is cut, two final tail
flushes are cut so that one copy of the newest tail survives, and then that
copy is lost. The first transaction returns. With H the same bounds have no
violation in 1,241,658 states.

### What the search does not show

- It covers small bounds. Runs with more commits, more checkpoints or a larger
  ring together with many crashes were not tried. "No violation" is no proof
  for larger histories.
- It judges rules, not code. The tests of `format2` judge the code.
- It has one group, at most eight ring blocks, one external data block and at
  most two images in a transaction.
- Homes and file data never fail, and a fault never hits a block that is still
  in the device cache.
- States are compared by 128-bit hashes.

- The searches above did not cover direct file data in reused blocks. With two
  flushes they had no data block at all, and with `DATA_CHECK` one block that
  nothing freed. That hid a violation. The next section corrects it.

## Correction of 2026-12-26: reuse of freed blocks

[META2c.6](format2-crash.md) found it with real operations. Transaction `t`
truncates a file and is acknowledged. The next one writes file data into the
freed blocks and is cut before its commit. Then the descriptor of `t` is lost,
as garbage or as its previous content. Recovery falls back to the state before
`t`, as the policy allows, but that state's blocks have been overwritten. In the
test 39 or 40 blocks were, one of them a mapping leaf. All three modes were
affected, `DATA_CHECK` for each commit without new data. The promise that no more
than the newest transaction is lost did not hold.

**Rule.** The [approved change](format1.md#reuse-of-freed-blocks): what the
newest acknowledged transaction freed takes no direct file data until the next
commit returns or a checkpoint completes.

**Model.** The model has now a file of one block with direct data. A transaction
overwrites it into one of three blocks, frees it or leaves it alone, in both
commit orders. After each recovery the file must have the contents that its
history gives it. `F` is the new rule. `data` is the order with `DATA_CHECK`.
Runs marked * leave kernel crashes out.

| Rules | Faults | Ring, commits, checkpoints, crashes | States | Result |
| --- | ---: | --- | ---: | --- |
| G+M+H | 1 | 6, 2, 1, 1 | 129,291 | 930 times other data in the file |
| G+M+H data | 1 | 6, 2, 1, 1 | 177,413 | 540 times other data in the file |
| G+M+H+F | 1 | 6, 2, 0, 4 | 16,366,708 | no violation |
| G+M+H+F | 1 | 6, 3, 1, 2 | 16,656,443 | no violation |
| G+M+H+F | 1 | 7, 3, 1, 2 | 20,724,608 | no violation |
| G+M+H+F * | 1 | 8, 4, 1, 1 | 6,504,444 | no violation |
| G+M+H+F data | 1 | 6, 2, 0, 3 | 9,354,834 | no violation |
| G+M+H+F data | 1 | 6, 2, 1, 2 | 2,849,402 | no violation |
| G+M+H+F data * | 1 | 6, 3, 1, 2 | 21,462,467 | no violation |
| G+M+H+F data * | 1 | 8, 4, 1, 1 | 10,475,709 | no violation |
| G+M+H+F * | 2 | 6, 2, 1, 3 | 37,584,491 | no violation |
| G+M+H+F * | 2 | 6, 3, 1, 2 | 60,314,073 | no violation |
| G+M+H+F data * | 2 | 6, 3, 0, 2 | 27,288,695 | no violation |
| G+M+H+F | 0 | 6, 2, 1, 3 | 447,195 | no refusal |
| G+M+H+F | 0 | 6, 3, 1, 2 | 872,786 | no refusal |
| G+M+H+F data | 0 | 6, 2, 1, 3 | 792,800 | no refusal |
| G+M+H+F data * | 0 | 6, 3, 1, 2 | 1,147,128 | no refusal |

The shortest counterexample to the old rule has one commit, one cut and one lost
block. The older searches give the same numbers of states as before.

**Limits.** One file of one block, three blocks outside the ring, and no image
that goes to a freed block. Unlike before, an image here names its attempt,
because it holds the mapping. The bounds of the other searches apply. The
[tests on real operations](../platform/simulator/tests/format2_crash/window.rs)
cover tree blocks, longer extents and the boundaries of the rule.

### A note on the decision paper

The paper's searches stopped at two crashes. The counterexample to G+M needs
four. B2 and P2 also write their tails twice and repair no copy, so the same
gap can be hidden there. They were not run again, because neither was chosen.
