# AFS-FORMAT1 · Q6 and Q7 decision paper

**Decided on 2026-12-25.** The owner chose a different mechanism and a narrower
policy: [decision and evidence](q6-q7-outcome.md). The text below is the paper
as it was reviewed. Its searches stopped at two crashes, which may hide a
missing tail repair in B2 and P2.

**Evaluation, 2026-12-21, revised after the review of PR #41. Nothing here is
approved.** This paper answers the evaluation that the [work checklist](TODO.md)
registers for [Q6](format1.md#open-review-items) (journal damage after
acknowledgement) and [Q7](format1.md#open-review-items) (tail fallback). The
owner chooses the mechanism and the fallback policy. Q6 mechanism approval,
Q7 approval, hybrid eligibility, META1, META2a and the format freeze stay
open. No encoder, decoder, mount path, test or CI job implements anything
below. Every program ran in a scratch directory outside the checkout, and
the repository gains no code, dependency or legacy-format change. No
threshold in the [guardrails](format1.md#performance-guardrails), no Q8
decision and no part of the accepted failure policy moves.

**Question.** What is the least costly design that preserves acknowledged
journal history, keeps retired history from returning and avoids mixed homes
under the agreed failures, while ordinary crashes stay recoverable?

## Result under the accepted policy

**The accepted policy** ([journal damage after acknowledgement](format1.md#journal-damage-after-acknowledgement))
allows one added fault per restart interval: one ring block or one tail slot,
garbage or reverted to its previous durable content. An interval ends at the
next crash, including a crash during recovery, so a previous fault can still
be visible in the next interval. An ordinary cut with adequate resources must
still leave a usable state. With an added fault, recovery must either
preserve acknowledged history or refuse with a typed, evidence-preserving
refusal before that group writes or flushes anything. The separate external
`DATA_CHECK` window stays as documented.

**No tested candidate meets the accepted policy.** In the original bounded
runs, A2, B2 and P2 had no reported Q6 violation with one added fault
in the entire history. All three can silently lose acknowledged history
after a second fault in a new interval if recovery was interrupted at its
fence. The [paired histories](#23-the-same-bytes-under-two-faults) establish
this result independently of the [state-count discrepancy](#410-bounds-assumptions-exclusions-and-reproduction).

| Design | One fault in the history (F1) | Faults in two intervals (F2) | Repair-gated two faults (G2, conditional) |
| --- | --- | --- | --- |
| Control (PR #40 rules) | fails: 15,716 losses, 168 mixed homes, 50 retired returns [E] | fails [E] | fails [E] |
| A1, witness without epoch | fails: retired history returns [E, D] | not run | not run |
| A2s, witness in the payload flush | fails: 3,906 false refusals on ordinary crashes [E, D] | not run | not run |
| B1, mirrored ring and plain tails | fails: loss, mixed homes, retired returns [E, D] | not run | not run |
| **A2**, witness with epoch rule | no violation in 1,022,767 states [E] | **fails**: 3,604 losses, 864 mixed homes in 8,110,751 states [E] | no violation in 4,063,292 states [E] |
| **B2**, everything written twice | no violation in 23,737,055 states [E] | not run. **Fails by a direct paired trace** [D] | not run |
| **P2**, second descriptor and parity | no violation in 10,000,428 states [E] | run killed for memory, no result. **Fails by a direct paired trace** [D] | no violation in 68,084,237 states [E] |

[E] denotes a reported exhaustive search within the stated bounds and
abstractions. [D] denotes an executed direct trace. [R] denotes reasoning
without execution. "No violation" counts only forbidden outcomes. Safe
refusals after a fault and the separately reported external `DATA_CHECK`
window losses are allowed. The search also records gap evidence. The
[results](#43-results) describe the checks and their limitations.

**Conditional guarantee.** G2 allows a second fault only after a recovery has
completed. It is weaker than the accepted policy, which this paper does not
change. The bounded G2 runs reported no forbidden outcomes for A2 and P2.
B2 has no G2 run. The owner has not changed the guarantee
([owner decisions](#owner-decisions)). F2 is a two-interval test of a policy
that allows further interrupted recoveries. A third copy was not evaluated.
Even surviving two faults would leave longer histories to address.

**Cost, for the record.** The three candidates spend differently and none
meets every deterministic limit ([pricing](#5-pricing)).

| Design | Spends | Misses |
| --- | --- | --- |
| A2 | one serial flush and 4 KiB per commit, two blocks per group | every flush row and every byte row |
| P2 (`R = 10` in the model) | 8 KiB per commit, a larger ring layout | every byte row, and keeps every flush row |
| B2 | 12 to 16 KiB per commit, half the ring | every byte row and the two-maximal-transaction rule at `J = 512` |

A follow-up note, [Q6 feasibility across interrupted recoveries](q6-feasibility.md),
asks whether any design over ordinary journal blocks can meet the accepted
policy across arbitrarily many interrupted recoveries, and names the
premises on which the answer depends. It changes no result below.

## Contents

1. [Contract](#1-contract)
2. [Ambiguity](#2-ambiguity)
3. [Candidates](#3-candidates)
4. [Evidence](#4-evidence)
5. [Pricing](#5-pricing)
6. [Recommendation](#recommendation)

## 1. Contract

### 1.1 Fault model

The ordinary model stays as the [restart contract](crash-contract.md) and
the [restart model](format1-model.md) have it:

- ordinary power cuts and torn persistence. At a cut, **any subset of the
  writes of the interrupted flush may persist**, and a 4 KiB tail or witness
  block may tear to an invalid block;
- kernel crashes with cache-visible writes, where the cache survives;
- honest flushes: a flush that returned made every earlier write durable. A
  flush that did not return, because of a cut or a failure, says nothing;
- lost replies after durability: the write finished, the caller never knew;
- failed flushes with uncertain persistence: recovery sees any subset;
- repeated interrupted recovery, with a crash at any flush boundary of
  recovery itself.

**Added fault.** One ring block or one tail slot becomes garbage, or reverts
to its previous durable content (a lost write), **per restart interval**.
Evidence blocks and copies, meaning the witness blocks, mirror ring blocks,
parity blocks and mirror tail slots a candidate adds, are under the same
fault and count as ring blocks or tail slots. Damage to homes is detected by
C1 to C3 and FSCK, and damage to file data is the data-check window or `EIO`.
Neither is part of Q6.

**When an interval begins and ends.** An interval begins at a crash, power
cut or kernel crash. The fault, if any, strikes one block while the device is
down, after the last flush of the previous interval and before recovery
reads its first block. The interval ends at the next crash. A crash during
recovery, at any flush boundary, ends the interval and begins the next, so a
history with `m` crashes has at most `m` faults.

**Failure independence.**

1. A fault damages one 4 KiB block. A candidate places a block and its copy,
   or evidence and the item it covers, in different blocks, and no single
   fault damages both.
2. A fault in interval *i + 1* is independent of the fault in interval *i*.
   That is the accepted policy. It is the assumption that makes F2 the
   relevant test.
3. **A fault does not announce itself.** Nothing outside the bytes tells
   recovery that a fault occurred, in which block, or that a second one will
   follow. Recovery learns about damage only from the bytes: a block that is
   blank, fails its checks or contradicts another block. **A reverted block
   that is still valid is invisible by itself**: a stale tail, witness,
   mirror or image passes its own checks.
4. External assumptions, outside what recovery can detect: honest flushes
   except as stated, whole-block faults, no fault while the group is
   running, and no second fault within one interval.

### 1.2 Boundaries, and what is durable at each

A2's witness bump, a completed recovery and restored protection are three
different boundaries. This paper uses these names.

| Boundary | Durable after it | Protection |
| --- | --- | --- |
| Recovery phase 1 and any refusal | Nothing written by this recovery. Every earlier byte, including earlier faults, is unchanged | none restored. A refused group stays as damaged as it was |
| Fence flush returned | The cache is durable. No recovery write exists yet | none restored |
| A2 bump written, flush not returned | The witness `(last, e + 1)` may be absent, torn or present. Any subset | none relied on |
| **A2 bump flush returned** | A valid witness at epoch `e + 1` and sequence `last` | **A2's evidence for the accepted prefix is restored** |
| Floor record or homes written, flush not returned | Any subset, within the [classification](format1.md#crash-classification) | unchanged |
| Final recovery tail flush returned | The final tail, epoch `e + 1`, floor 0. Installed history needs no ring protection | **completed recovery**. B2 and P2 protection (the mirror tail is written in the same flush) is restored here |
| Failed flush | Any subset of the writes since the last flush that returned | as at the previous boundary |
| Interrupted repair | As the row of the interrupted step | as at the previous boundary |

**The G2 predicate, as the model implements it.** Faults are injected only
while the device is down. The model keeps one counter, `fint`. A fault is
allowed if fewer than `fmax` faults have occurred and `fint` is below its
limit of one. The fault increments `fint`. In F1 and F2 a crash resets `fint`
to zero, so every interval may take a fault. In G2 a crash does not reset it,
and `fint` returns to zero only when a recovery completes, which means its
final tail flush has returned and the group reached the running state. A
refusal completes nothing. The model ends the history at a refusal, so
repeated restarts of a refused group, and faults that accumulate on one,
are **not modelled**. G2 is stricter than A2's own bump boundary: it gates on
the completed recovery, and the model does not test the interval between the
bump flush and the final tail separately.

### 1.3 Outcome requirements

1. **Ordinary crash.** With adequate resources and honest flushes, an
   ordinary crash yields a usable state: install, discard of an
   unacknowledged newest transaction, or end of the ring. **Every false
   refusal is counted**, and the target is zero.
2. **Added fault.** Either a valid recovery that preserves every
   acknowledged transaction, or a specific, evidence-preserving refusal
   before that group writes or flushes anything.
3. **Never:** a silent rollback of acknowledged history, a retired
   transaction returning, mixed homes (homes of two different states), or
   replay across an unverified gap. A search past a gap may supply evidence
   for a refusal and never authority to replay across it.
4. **Three kinds of failure stay apart.** A typed *preflight* refusal, with
   zero writes and flushes, differs from an I/O failure after the first
   mutation, and from a resource refusal and a counter exhaustion
   ([section 3.4](#34-q7-the-tail-fallback-policy-for-each-candidate)).

### 1.4 What the candidates preserve

Two-flush control, the experimental `DATA_CHECK` order and its documented
window for the newest uncovered external data, R2, F1, the pre-write fence,
mandatory C8 (XXH64), the Q8 retention budgets, zero writes and flushes on a
refusing group's preflight or diagnostic, and per-group scope: a later
group's refusal does not undo an earlier group's recovery. The rows of the
[Baseline](format1.md#baseline), [Deterministic limits](format1.md#deterministic-limits),
[Timed limits](format1.md#timed-limits) and [Choosing the commit order](format1.md#choosing-the-commit-order)
tables are not edited. The [pricing](#5-pricing) states each miss.

## 2. Ambiguity

Recovery reads bytes. It does not know whether a transaction was
acknowledged. The *model's* knowledge of acknowledgement is a label on the
history, and no recovery rule may use it. In every paired row below, the
**shared outcome** is the intersection of three sets: what the contract allows
for history X, what it allows for history Y, and what recovery can actually
do with the stated bytes. An action that the bytes make impossible, for
example installing a transaction whose descriptor is blank, is not feasible
and is not in the intersection.

### 2.1 Paired histories

`t` is the newest transaction. X and Y are two histories that leave the
**same bytes**. Rows marked *single* have one history and no partner.

| Case | History X | History Y | Bytes recovery reads | Allowed for X | Allowed for Y | Feasible for the bytes | Shared outcome |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **H1** missing newest descriptor | An ordinary cut in the commit flush, which did not return. Images and data persisted, the descriptor did not | Acknowledged, then a lost write removed the descriptor (fault) | Identical in the control: images and data present, descriptor position empty | discard, end | install, refuse | end (no descriptor to install) or refuse | **empty**. `end` is a silent rollback for Y, and `refuse` is a false refusal for X |
| H1c | Complete commit, reply lost (ordinary) | none | descriptor, images, data | install | | install | single: install |
| **H2** missing newest image | An ordinary cut, one image missing | Acknowledged, then one image lost | Identical in the control: descriptor and other images present | discard, end | install, refuse | discard, refuse (the image cannot be installed) | **empty** |
| H2a | The ordinary cut of H2 | none | as H2 | discard, end | | discard | single: discard |
| **H3** missing middle descriptor | not producible with honest flushes: the writer issues `t + 2` only after `t + 1`'s flush returns | `t + 1` lost, valid `t + 2` present | `t + 2` valid at its expected position, `t + 1` absent | none | refuse | end, refuse | single: refuse. Evidence beyond the gap justifies the refusal and never authorizes replay across it |
| H3b | | the same history, judged for the outcome at `t + 2` | as H3 | none | refuse | end, refuse | single: refuse |
| **T3** | Discarded `t` at epoch `e`, retired by the final recovery tail (epoch `e + 1`). A new `t'` reuses the position. **One lost write reverts the newest tail slot** (fault) | none: a single history with one fault | The older tail at epoch `e`, retired `t` at its expected position, its images and data intact | end or typed refusal | | install, end, refuse | single: end or typed refusal. The retired `t` stays retired |
| **T3b** | An ordinary history: acknowledged `t`, power cut, **no fault**, the newest tail never written | none | The same bytes as T3 in the control and in B1 | install | | install, end, refuse | single: install. The acknowledged `t` returns |
| T3 against T3b | T3b (an acknowledged install is required) | T3 (install is forbidden) | identical bytes | install | end or typed refusal | install, end, refuse | **empty**. No rule over these bytes passes both |
| **H5** | **One history:** an ordinary tear of the newer slot during a publication, and one lost write reverting the sole older slot | none | A tail two publications old, a larger current-epoch sequence at its next position | | | install, end, refuse | single: refuse, since a larger sequence at the expected position is evidence of a lost tail |
| H6 | none | A lost write reverts the stale slot, latest intact | Latest valid `k`, stale slot holds `k - 3` | | use the latest, or refuse typed | use, refuse | single |
| H7a | none | Latest tail lost after reuse, later epoch visible | A later-epoch descriptor at a reused position | | refuse | refuse | single: refuse, future epoch |
| H7b | none | Latest tail lost after reuse, nothing later visible | The older tail, valid history from it, no sign of the loss | | refuse, or the true state | install, end | single: **no rule over the bytes can tell** |

The scratch run `traces67.py` confirms that, in the control, the media of the
H1 cut and of the acknowledged loss are identical block for block, once the
cut left the new data block. In A1, A2, A2s, B1 and B2 the media differ (the
witness or the copies), which is the evidence those designs add. The two
histories of H2 were driven as traces and not byte-compared. The H5 to H7
rows are single histories checked as categories of the exhaustive runs
(section 4.9), and not as individual traces.

### 2.2 Why the obvious fixes leave gaps

| Fix | What it leaves |
| --- | --- |
| Checksums on each block | A missing block has no checksum. Absence is the ambiguity |
| Stricter pair checks on the tails | They check slots against each other. T3 has two valid slots and a consistent pair |
| A second descriptor alone, with no copy of the images | A missing image stays missing ([Q6](format1.md#journal-damage-after-acknowledgement)) |
| Scanning farther | The scan can only find a descriptor *beyond* the gap, as evidence. It refuses H3 but cannot tell H1: nothing lies beyond the newest transaction. A scan reads file bytes in hybrid rings |
| Mirroring the ring but not the tails (B1) | Every ring item is covered. The tail loss of T3, H5 and H7b is not |

**What separates indistinguishable histories.** Two routes were found:

1. **An ordering barrier.** Evidence written after the payload flush and
   before the acknowledgement. An ordinary cut cannot leave it while the
   payload is incomplete, since the barrier orders the two. This costs one
   more serial durability step.
2. **Redundancy.** After an acknowledged commit every item was durable, so
   one fault leaves all but one of them, and the candidate rebuilds or reads
   the survivor. An ordinary cut before the acknowledgement may leave
   **any subset** of the transaction. The candidate cannot rebuild an
   arbitrary subset and must classify the loss as an incomplete newest,
   unfollowed, uncovered transaction and discard it. Redundancy therefore
   separates the histories only while the redundancy itself is intact: after
   an earlier unrepaired fault, an ordinary cut and an acknowledged commit
   with a fault can leave the same bytes
   ([section 2.3](#23-the-same-bytes-under-two-faults)). This route costs
   bytes and no flush, and the tails need it too.

Evidence in the *same* flush as the payload does not separate them. While
that flush has not returned, any subset may persist, so the evidence alone
can be durable while the payload is not. After a cut or a failed flush that
is a false refusal on an ordinary crash ([A2s](#45-rejected-designs)). The
persistence occurs during a flush that did not return, or on an uncertain
failure. A successful honest flush cannot omit the descriptor.

### 2.3 The same bytes under two faults

These short histories use an empty live ring with previously blank target
positions, unchanged tails and homes, no active floor, no successor, one
indispensable metadata image `I`, and no external-data fault. The outcomes
were predicted before they were run (`pred_pair.md`). Y's two faults fall in
two different intervals, so each is allowed by the accepted policy. Between
them the first recovery is cut at its **fence**, before it has written
anything, so it repairs nothing. The comparison is of the full durable
observations (every block that recovery reads), and not of the history
labels.

| Candidate | X: ordinary cut | Y: acknowledged, fault, cut at the fence, fault | Durable bytes (both) | Action | Fails |
| --- | --- | --- | --- | --- | --- |
| P2, one image, `PAR = I` | An ordinary cut in the payload flush with only `D` and `D'` persisted | The flush returns and the commit is acknowledged. Interval 1: `PAR` reverts to blank. Recovery starts and is cut at the fence. Interval 2: `I` reverts to blank | `D`, `D'`, blank, blank | no image can be obtained: `PAR` and `I` are blank. X must discard, so recovery discards | Y loses an acknowledged transaction: **silent rollback** [R: the model's transactions have two images] |
| P2, two images (the model) | `D`, `D'` and `I2` durable, `I1` and `PAR` missing | Interval 1: `PAR` reverts to blank. Cut at the fence. Interval 2: `I1` reverts | `D`, `D'`, blank `I1`, `I2`, blank `PAR` | The model discards without a valid parity tag. With raw bytes, XOR of zero and `I2` would yield `I2`, which fails the checks for `I1` | the same [D] |
| B2 | Both descriptor copies and both copies of `I2` present, both copies of `I1` missing | Interval 1: the mirror of `I1` reverts. Cut at the fence. Interval 2: the primary `I1` reverts | both descriptors, both copies of `I2`, no copy of `I1` | discard | the same [D] |
| A2 | A valid `D`, no `I1`, intact `I2`, no new witness | Acknowledged, with the witness written and flushed. Interval 1: the newest witness reverts. Cut at the fence. Interval 2: `I1` reverts | `D`, no `I1`, intact `I2`, no witness for `t` | discard. This agrees with the F2 failure of the exhaustive run, which reached the same shape by a cut after the fence | the same [D, E] |

The model run executed the three two-image histories and compared the durable
blocks. They were identical in all three, and the action in X and Y was
`discard` ([section 4.7](#47-the-paired-histories-under-f2)). X must stay
usable, so recovery drops the incomplete newest transaction. Y cannot
silently drop it, and with no reconstructible image Y requires a refusal.
**The candidate's rules cannot take a refusal here**, because the same bytes
must discard for X. The requirement that fails is the one against silent
rollback. This is an indistinguishability result for these layouts and these
actions. It is not a universal impossibility theorem. A design with a third
copy, or one that writes repair evidence before the fence, was not
evaluated. The fence is a decided guardrail and this paper does not move it.

## 3. Candidates

All candidates keep the tail slots A and B, the image formats, the chain,
R2 and F1, and the recovery phases. Write order is "data, then journal, as
in the control" unless stated. The control is the rules of
[PR #40](https://github.com/umutdenizbalkan/AstraFS/pull/40) (`C0` in the
scratch runs).

### 3.1 A: independent durable commit evidence

**A2.**

- **Placement.** Two witness blocks `W0` and `W1`, in the journal region
  outside the ring and outside the tail slots. The ring shrinks to
  `R = J - 4`.
- **Content and checksum.** An envelope with its own magic, the block's
  address and the witness sequence `w` as its generation, then the epoch `e`
  and an identity field. **C2** covers `[0, 4092)` and checks the block. C1
  covers the volume header and is not the witness's checksum. The identity
  field is the C5-style checksum of descriptor `w`. The model checks only the
  sequence and the epoch, so the identity field is a proposal and no model
  result depends on it.
- **Selection.** Read both blocks. A blank or invalid block is absent and
  reported. Of two valid witnesses select the larger `(epoch, w)`. **A tie**
  on `(epoch, w)` requires equal identities, and either block is then used. A
  tie with different identities refuses. A missing, torn or stale witness
  covers nothing. A witness with an epoch below the tail's is stale and
  ignored.
- **Covered range.** At epoch `e`, every transaction with sequence in
  `(c, w]`, **above the tail's `c`**, is mandatory. A scan that ends below
  `w`, or a mandatory transaction whose image fails, refuses. A witness at
  or below `c` covers nothing, since those transactions are installed. A
  witness above `c + floor(R / 2)` is out of range and refuses, as the floor
  bound does. The mandatory coverage is the larger of the floor `a` and `w`.
- **Ordering.** Commit: payload flush, then write the witness to the slot
  that does not hold the newest valid witness, flush, then acknowledge. The
  previous valid witness stays durable until the new one is.
- **Recovery bump.** After the fence, a recovery that will publish a final
  tail writes the witness `(last, e + 1)` to the slot that does not hold
  the newest witness, and flushes. `last` is the newest accepted sequence,
  or `c` if it accepted none. The identity is the C5 checksum of the newest
  accepted descriptor, which has the **old** epoch `e`. For an **empty
  prefix** it is the tail's own chain value, the checksum of descriptor `c`.
  Descriptor `c` may already be gone from the ring, and recovery never
  reads it: the tail carries the value.
- **Epoch rule.** Witness epoch `e + 1` with tail epoch `e`: recovery was
  in progress, accept only sequences `<= w`, and history beyond is retired.
  Witness epoch above `e + 1`: refuse, "witness epoch jump". Witness epoch
  below `e`: ignored. Witness epoch equal to `e`: normal coverage.
- **Witness sharing the payload flush.** Rejected ([A2s](#45-rejected-designs)).

**A1** is A2 without the epoch rule: the witness holds a sequence only. It
fails on retired history ([rejected designs](#45-rejected-designs)).

**The data-check window.** In the model A2 shows no loss in the documented
window: the witness makes the newest acknowledged `DATA_CHECK` transaction
mandatory, so damaged external data installs with `EIO` and does not
discard. The owner's window decision is not changed here.

### 3.2 B: redundancy

**B2 (two copies of everything).**

- **Replicated.** Every descriptor and image, written to the ring and to a
  mirror ring at a fixed offset. Every tail publication, written to the
  tail slot and to a mirror tail slot of the same parity (`TM` for even
  `k`, `TM2` for odd `k`).
- **Placement.** Ring copy `R_copy = floor((J - 4) / 2)`. Tails and mirror
  tails at the front. **An odd `J`** leaves one block unused, so usable
  space is `J - 5` blocks. `J = 512` is even. A copy and its original are
  different blocks. The model ring is even and does not exercise odd `J`.
- **Ordering.** Both copies in the **same flush** as the original. No extra
  serial step. Any subset may persist while the flush has not returned.
- **Conflict detection.** Compare both copies using the convention in
  [section 3.6](#36-identity-of-copies). Tail copies of the same `k` must
  agree or recovery refuses "tail copies differ". A copy of `k - 1` must satisfy the pair
  predicate. Older stale copies are ordinary partial persistence and are
  ignored. For ring items a block valid in one copy and absent or invalid
  in the other is not repaired. The valid copy is used, and the damaged
  one stays until its position is reused.
- **Authoritative choice.** Use the current valid copy. Refuse conflicting
  copies of the same logical publication under the chosen convention.
- **Repair.** A writable recovery installs from the valid copy and writes
  the final recovery tail with its mirror together.
- **Capacity.** The ring halves. At `J = 512`, `R_copy = 254`, so two
  maximal transactions (502 blocks) do **not** fit, which breaks the rule
  that the ring holds two maximal transactions. Two of them need
  `R_copy >= 502`, so `J >= 1,008`.

The first attempt, **B1**, mirrored the ring and left the tails alone. It
fails on tail loss. B2's first form had one mirror tail block. It refused
after an ordinary tear of the newest publication, because the tear destroyed
the previous copy. Two mirror blocks, one per parity, fixed it.

### 3.3 A combined candidate: P2

**P2** is cheaper than B2 and needs no extra flush. Its model run uses a ring
of ten positions, `R = 10`, for transactions with two images, five positions
each.

- **Ring layout per transaction** with `n` images: `[D, D', I1 … In, PAR]`.
  `D'` is a second copy of the descriptor at the next position, and `PAR` is
  the XOR of the images. The transaction takes `n + 3` positions, and the
  next descriptor is at `pos + n + 3`.
- **Descriptor.** Use either current valid copy. Refuse a conflict between
  copies of the same publication ([section 3.6](#36-identity-of-copies)).
- **Tails.** Mirrored as in B2: `TM` and `TM2`, same flush.
- **Ordering.** One payload flush, as in the control. No extra step.
- **Capacity.** `R = J - 4`. The largest transaction takes `250 + 3 = 253`
  positions, so two of them (506) fit in 508 at `J = 512`.
- **Cost.** `D'` and `PAR` add 8 KiB to every commit.

**Classification of a transaction under P2.** A cut may leave any subset of
the transaction, so the rule is not "two bad blocks refuse". An ordinary
crash must stay usable.

| Situation | Bytes | Action |
| --- | --- | --- |
| Loss of redundancy alone | At least one descriptor passes, all images pass, and the descriptor replica is missing or invalid or the parity bytes disagree with the computed XOR | Report reduced redundancy. Continue with the ordinary transaction checks, including external data |
| Recoverable damage | Exactly one image fails, every other image passes and at least one descriptor passes | Try XOR reconstruction. Apply the same envelope, body, image and applicable binding checks as for a read image, including C6, C7 and C8 where applicable. Continue with the ordinary checks on success. On failure apply the image-failure rule below |
| Incomplete newest, unfollowed, uncovered transaction | two or more images fail, or one image fails and cannot be rebuilt, and no valid successor, no floor and no witness covers it | Discard under the [decision table](format1.md#decision-for-a-transaction). **This is not a refusal.** An ordinary cut produces it |
| Missing or invalid mandatory history | the same damage, but a valid successor follows, or a floor covers it | Refuse, "image failure" |

The proposed 4 KiB `PAR` is a raw XOR. It has no separate validity bit or
sequence field. With all images present, recompute the XOR for comparison.
With one missing image, only a fully validated reconstruction can be used.
Neither a blank-looking page nor a presumed sequence tag decides the case.
If neither descriptor passes, use the missing-descriptor or conflict rule
as applicable. A valid image set still needs the external `DATA_CHECK`
decision, and a valid rebuilt image does not bypass it. A binding
contradiction in a complete set retains its own refusal.

**Raw XOR against the model's tagged `PAR`.** The abstract model requires
exactly one missing image, a valid `PAR` tagged with the transaction
sequence and a rebuilt image with the identity the descriptor names. The runs
do not establish equivalence between that predicate and the raw-byte
proposal. A scratch check (`xor2.py`, Python 3.13.18, no arguments, which reads the CRC32C and envelope helpers from the part of `addr_check.py` before its line `bm = envelope`) shows what the raw rule must catch.
Take two generation-2 metadata images `I1` (home address 1027) and `I2`
(home address 1031), each with a valid C2, and `PAR = I1 XOR I2`. Rebuilding
`I1` from the true parity gives `I1` exactly (C2 `0xd4c2e77c`). From a
**zero** parity the rebuild is `I2`: its C2 is valid, but its address field
names 1031 and the entry names 1027, so the binding check rejects it. From a
**stale** generation-1 parity the rebuild has a valid C2 as well, because
the fixed-length CRC32C calculation with the project's initial and final
XOR is affine. The XOR of three equal-length C2-sealed blocks therefore still
passes C2. That does not establish a valid image. Its stored C2 is `0xa2d35c17` and not the C2
`0xd4c2e77c` that the descriptor entry records for `I1`. **C2 alone therefore
cannot validate a rebuild.** The descriptor entry's checksum and the
address and generation binding must pass.

A failed reconstruction is an image failure. The decision table requires
refusal when followed or mandatory and discard otherwise. A cut can interrupt
the newest uncovered transaction without damaging an earlier durable one.
The [targeted tests](#47-the-paired-histories-under-f2) discarded a
transaction with both images missing and installed one with `I1`
missing and `I2` and parity present.

### 3.4 Q7: the tail fallback policy for each candidate

One table covers every candidate. The mirror-tail candidates use *top `k`
across four slots*. "Pair" means the strict
[adjacent publication](format1.md#adjacent-publications) predicate.

| State | Control | A2 | B2 and P2 |
| --- | --- | --- | --- |
| Initial format (`k = 1` in slot B, A blank) | Accept | Accept. No witness yet means no coverage | Accept. Format also writes the mirror with the same content |
| One valid slot | Accept as the sole tail. **It cannot prove that no newer tail existed** | Accept, and judge it by the witness: epoch equal, normal coverage `(c, w]`; epoch `e + 1`, recovery in progress, accept `<= w`; a mandatory transaction missing refuses | The newest copy among four slots. After a successful publication flush, one fault leaves the other copy of that publication intact |
| Both slots unusable | Refuse, "no valid tail" | Refuse | Refuse when all four are unusable |
| Adjacent pair | Accept the newer slot | Same | Same |
| Contradictory pair | Refuse, "tail pair" | Same | Refuse "tail pair". Two valid, different copies of the same `k` refuse "tail copies differ" |
| Witness epoch more than one above the tail's | not applicable | Refuse, "witness epoch jump" | not applicable |
| Reverted or missing newest publication | Not detectable. Silent rollback or loss (T3, H5, H7b) | Detectable when it matters: a witness epoch above the tail's accepts only `<= w`, so the retired `t` stays out. A reused position with a larger sequence refuses "accepted transaction missing" | For a completed publication one copy survives a single fault. Both copies can be absent after an interrupted publication |
| Reverted stale slot, latest intact | Refuse, "tail pair" | Same refusal | The stale copy is ignored if older than `k - 1`: recovers |
| Active floor `a` | `c < a <= c + floor(R / 2)`, else refuse. Every transaction through `a` must be present | Same with `R = J - 4`. The mandatory coverage is `max(a, w)` | `c < a <= c + floor(R / L)`, `L` the smallest transaction length: 2 for B2, 4 for P2 (three positions plus an image) |

**Order from classification to writer admission.**

1. *Phase 1, read only.* Read the tails (and the witnesses for A2), then the
   ring. Classify. A refusal writes and flushes nothing. Reserve before the
   fence every resource and every counter increment this recovery needs.
2. *Fence.* One flush, before the first write.
3. *Witness bump* (A2 only): write `(last, e + 1)`, flush.
4. *Floor record, only if needed.* **Publish a floor only when installing
   through `t` and the tail's current floor does not already cover `t`.**
   Example: `c = 1`, `k = 2`, floor 2, accepted `t = 2`, no successor. A
   floor record with floor 2 and `k = 3` would repeat the same floor with an
   unchanged `c`, which the
   [adjacent publication](format1.md#adjacent-publications) table does not
   admit. Reuse the covering floor. If a later accepted transaction exceeds
   the current floor, publish a higher floor, as the table's first row allows.
   Flush after a published floor record only.
5. *Homes*, then flush. A repeated home keeps the **distinct versions** of
   the logged image in transaction order ([Q8](format1.md#recovery-bounds)).
6. *Final recovery tail*, epoch `e + 1`, floor 0, then flush. When the floor
   record was reused, the previous slot is that existing record and the final
   tail follows the table's completion row.
7. *Writer admission* after step 6 returns. On reopen every decision is made
   again from the bytes.

**Counter reservations and refusals.** Phase 1 knows how many publications
recovery needs: one with a covering floor or with nothing to install, two
with a new floor record. It reserves only those increments of `k` before the
fence. **Counter exhaustion** is a typed refusal after phase 1 and before the
fence, naming the field, with zero writes. A **resource refusal** is the
Q8 typed resource error, also before the fence. A **failed I/O** after the
first write is neither: it is an I/O failure after mutation, and the next
recovery repeats the decision. The scratch search implemented the floor reuse
and nothing else of this paragraph. It has no counters and no resource
budget.

**Cases.**

| Case | Behaviour |
| --- | --- |
| No-install recovery | Fence, bump (A2 only), final tail |
| Repeated home | Each writable recovery validates and retains each distinct version afresh, then installs in transaction order. The model keeps only the newest version for installation |
| Existing floor reused | One fewer flush and one fewer tail publication, saving one block for the control and A2 or two for B2 and P2 |
| Raised floor | A floor record above the first, within the range check. The model cannot reach it: its checkpoint and commit do not overlap, so this case is **reasoned and not executed** |
| Crash after repair | Epoch `e + 1` is in the tail and the witness: normal |
| Exhaustion before the fence | Typed error, zero writes and flushes |
| Preserving the old recovery path | The newest witness is never overwritten, since the slots alternate. The older tail slot is overwritten only by the next publication. B2 and P2 keep the mirror |

### 3.5 Hybrid stays disabled

Hybrid remains off ([raw hybrid images](format1.md#raw-hybrid-images-at-the-expected-cursor)).
This paper approves nothing about it. What each design assumes:

- **A wrap in a variable-length hybrid ring** can bring the expected cursor to
  a position that holds a raw kind-2 image. That is a read at the *expected
  cursor*, the one position the tail names. It is **not** a scan beyond a gap,
  which reads positions the tail does not name. The control already reads the
  cursor position and must treat file bytes as untrusted.
- **A2** adds two reads at fixed addresses that file content never reaches.
- **B2** reads the mirror ring at a fixed offset from the cursor, so a raw
  image can sit at the mirrored cursor as well. It doubles the exposed
  positions and halves the ring, so wraps come twice as often.
- **P2** reads `D'` at the next position and `PAR` at the end of a
  transaction whose length comes from `D`. Both are positions that file
  content can occupy in a hybrid ring. Parity over raw file images mixes
  untrusted bytes into a rebuild, which is safe only if the rebuilt block
  passes the checks a read block passes.
- **Rule for all.** Arbitrary file bytes are never authority. A cursor read
  accepts a block only when it passes C2, the envelope, the epoch and the
  chain. Preserve the [predecessor rules](format1.md#predecessor-chain),
  including typed refusals for a genuine chain conflict or a future epoch.
  The diagnostic state for hybrid binding stays open under the
  [recovery bounds](format1.md#recovery-bounds). None of the candidates
  bounds it. B2 must examine both copies to detect disagreement. P2's
  rebuild needs a parity accumulator and a scratch page.

### 3.6 Identity of copies

The existing [block envelope](format1.md#block-envelope) stores the block's
address at byte 8, and C2 covers it. A copy at another address cannot keep
identical bytes and also satisfy the unchanged physical-address check. As
isolated arithmetic, the generation-2 valid first descriptor fixture with
only its address changed and the block resealed has C2 `0x3654d645` at
address 5 (the model note's value), `0x2c2b69f2` at address 7 and
`0xe49cb354` at address 8 (scratch `addr_check.py`). These values illustrate
the identity issue and say nothing about a valid replay pair.

Two proposals. The owner has not chosen either, and the model abstracts
both.

1. **Logical copy convention.** A copy carries the primary's address in its
   envelope, so the two blocks of one publication are byte-identical. The
   decoder is told which physical block it reads and checks that the
   address field equals the **primary's** address and that the block sits at
   a copy position. Equality of copies is then byte equality, and C5 uses
   the one C2 value. A block of another logical address fails. A misdirected
   write of identical content into the copy position validates, which does no
   harm because the content is identical.
2. **Physical resealing.** Each descriptor or tail copy has its own address and C2.
   Validate each physical address and checksum first. For descriptors and
   tails, normalize the address to the primary's and recompute C2. Compare
   the full normalized contents. C5 uses the normalized descriptor's C2.
   An image's address continues to name its home.

**Recovery with copies.**

- *Sole replica.* One valid copy, the other missing, invalid or blank:
  use it and report the other.
- *Stale valid copy.* A copy that passes its checks but holds an older lap,
  epoch or sequence is classified like any block at that position: older lap,
  end of the ring. A current copy beside a stale one wins by the existing
  classification, since a valid successor outranks an end.
- *Same-publication conflict.* If two valid copies of one item with the
  same sequence, epoch and logical position disagree under the chosen
  convention, refuse before any write or flush. Apply the same comparison
  to tails of equal `k`, with refusal "tail copies differ" on disagreement.

The model abstracts the envelope address, volume, group, level and CRC
checks. It represents a copy by the identity of its descriptor and compares
identities. It tested a healthy pair, either copy missing and a stale plus a
current copy ([section 4.8](#48-copy-checks)). It did not model the address
field, so it does not choose between the two proposals.

## 4. Evidence

### 4.1 Method

An exhaustive search over a bounded state machine in Python 3.13.18, written
in scratch and not committed. The state is the media (durable, cache,
previous durable content), the writer's memory, the acknowledged history and
the set of retired descriptor identities. A power cut keeps any subset of
the pending writes, and tail, witness and home blocks may tear to an invalid
block. **Ring, mirror, parity and data blocks are not torn in the model.** A
tear can invalidate a block while a reversion can leave a valid earlier
block. For instance, the [A1 trace](#45-rejected-designs) uses a retired
descriptor that can pass under an older tail. Invalid bytes at that
position would instead end the scan. The two events are not interchangeable.
The search makes no coverage claim for torn ring blocks. A
kernel crash keeps the cache. A fault is allowed only while the device is
down.

- **Volume.** One group, a ring of six positions (ten for P2, which takes
  five positions per two-image transaction), three data blocks, one file,
  modes two-flush and `DATA_CHECK`.
- **Bounds.** At most 3 commits and 2 crashes (`cmax = 3`, `kmax = 2`), and
  `fmax` faults in all, at most one per interval (`fint = 1`).
  - `F1`: `fmax = 1`, one fault in the whole history.
  - `F2`: `fmax = 2`. A crash resets `fint`, so each interval may take a
    fault. This tests two intervals under the accepted policy.
  - `G2`: `fmax = 2`. A crash does not reset `fint`. It returns to zero
    only when a recovery completes ([G2 predicate](#12-boundaries-and-what-is-durable-at-each)).
    This is a weaker, conditional rule.
- **Faults.** Garbage or a lost write on a descriptor, image, tail slot,
  witness, parity, mirror block or data block, including a slot that the
  same crash tore.
- **Checks on every recovery.**
  - *False refusal*: a refusal with no fault.
  - *Loss of acknowledged*: recovery stops before an acknowledged sequence.
  - *Retired returns*: recovery accepts a descriptor recorded as discarded.
  - *Resurrection*: recovery accepts a state not in the history's lineage.
  - *Mixed homes*: homes disagree with the recovered sequence.
  - *Gap evidence*: a valid descriptor beyond a gap.
  - *Loss in the documented window*: an acknowledged `DATA_CHECK` commit
    lost to damaged external data.
- Each reachable state is checked once. Counts of states do not establish
  equivalence between designs, and no row below claims it.

**Coverage.** Both commit orders (modes `2F` and `DC`). A crash before every
flush of a commit, checkpoint and recovery, which covers partial home
installation and every new publication. Power cuts keeping any subset of the
pending writes, and an OS crash that keeps the cache. Faults on the
protection itself (witness, mirror, parity and mirror tail faults). Ring wrap
and reuse (a ring of six positions holds two transactions, so three commits
reuse a position). Two intervals, and an interruption before the repair is
restored, in `F2` against `G2`.

Transition pseudocode, shared by all candidates:

```text
commit(t), two flushes:
            write data; flush
            write D, images [and D', PAR | mirrors]; flush
            [A2: write W to the slot not holding the newest valid W; flush]
            acknowledge
commit(t), DATA_CHECK:
            write data, D, images [and D', PAR | mirrors]; flush
            [A2: write W to the slot not holding the newest valid W; flush]
            acknowledge
checkpoint: write floor record [+ mirror]; flush
            write homes; flush
            write checkpoint tail [+ mirror]; flush
recover:    classify (read only)            -> refuse: zero writes
            flush                           ; fence
            [A2: write W(last, e+1); flush]
            if installing and the floor does not already cover t:
                           floor record [+ mirror]; flush
            homes; flush            ; only when installing
            final tail, epoch e + 1 [+ mirror]; flush
```

What the search implemented of the rules in [section 3.4](#34-q7-the-tail-fallback-policy-for-each-candidate):
the floor reuse, the witness epoch rule, mirrored tails with the top-`k`
selection, and the pair check. It did not implement counter reservations, a
resource budget, distinct versions of a repeated home (a home takes the
newest accepted image), the witness identity field, or the envelope and chain
checksums.

### 4.2 The control reproduces the known failures

`F1` on the control (579,156 states). Counts of recoveries:

| Check | Count |
| --- | ---: |
| Loss of acknowledged | 15,716 |
| Mixed or wrong homes | 168 |
| Retired transaction returns | 50 |
| Gap evidence | 2,288 |
| Loss in the documented window | 2,324 |

The shortest losses: garbage or a lost write on a descriptor or image after
one acknowledged commit and one crash; a lost newest tail slot after three
commits and a checkpoint. The control had no false refusal without a fault in
any run.

### 4.3 Results

All runs: `cmax = 3`, `kmax = 2`, one file, modes `2F` and `DC`, tail faults
on. A dash means zero. The first group has no fault and counts false
refusals.

| Run | Design | States | False refusals | Loss of ack. | Retired returns | Mixed homes | Window loss |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| no fault | control | 21,500 | - | n/a | n/a | n/a | n/a |
| no fault | A1 | 28,864 | - | n/a | n/a | n/a | n/a |
| no fault | A2 | 32,184 | - | n/a | n/a | n/a | n/a |
| no fault | **A2s** | 49,285 | **3,906** | n/a | n/a | n/a | n/a |
| no fault | B1 | 291,558 | - | n/a | n/a | n/a | n/a |
| no fault | B2 | 467,464 | - | n/a | n/a | n/a | n/a |
| no fault | P2 | 213,067 | - | n/a | n/a | n/a | n/a |
| F1 | control | 579,156 | - | **15,716** | **50** | **168** | 2,324 |
| F1 | A1 | 888,228 | - | - | **50** | - | - |
| F1 | **A2** | 1,022,767 | - | - | - | - | - |
| F1 | A2s | 1,579,235 | **3,906** | - | **100** | - | - |
| F1 | B1 | 12,214,399 | - | **384** | **2,790** | **384** | 12,892 |
| F1 | B2 | 23,737,055 | - | - | - | - | 22,304 |
| F1 | **P2** (`R = 10`) | 10,000,428 | - | - | - | - | 11,624 |

The *window loss* column is the [DATA_CHECK window](format1.md#data-check-commits)
of data damaged after the acknowledgement. It is a documented outcome,
unchanged by the candidates that do not close it. A2 shows none because its
witness makes the newest acknowledged transaction mandatory, and it costs a
second flush.

The F1 runs also count refusals, the allowed outcome under a fault: A2
124,018, P2 32,092, B2 66,364. **Reconciling the classification.** The runs
report zero false refusals because an ordinary cut never leaves a followed,
covered or mandatory transaction incomplete: it takes the discard row. The
refusals counted here all follow a fault.

### 4.4 Targeted paired traces

`traces67.py` drives a single history to each cell of the
[paired table](#21-paired-histories). **Predictions were written first**
(`pred67.md`) and the program was run afterwards. Cases H1 to H4 were driven.
P2 was run exhaustively and not in these traces.

| Case | Control | A1 | A2 | A2s | B1 | B2 |
| --- | --- | --- | --- | --- | --- | --- |
| H1a, cut | end, ok | end, ok | end, ok | end, ok | end, ok | end, ok |
| H1b, acknowledged and lost | **end, violates** | refuse | refuse | refuse | install | install |
| H1c, reply lost | install | install | install | install | install | install |
| H2a, cut | discard, ok | discard | discard | discard | discard | discard |
| H2b, image lost | **discard, violates** | refuse | refuse | refuse | install | install |
| H3, middle lost, outcome at seq 3 | **end, violates** | refuse | refuse | refuse | install | install |
| H3b, the same history, outcome at seq 4 | **end, violates** | refuse | refuse | refuse | install | install |
| H1a* , witness persisted by a flush that did not return | | | | **refuse, violates** | | |
| T3, newest tail slot reverted (slot A / slot B) | **install, violates** / refuse, tail pair | **install, violates** / refuse, tail pair | end / refuse, tail pair | end / refuse, tail pair | **install, violates** / refuse, tail pair | end for each of the four slots |
| T3b, acknowledged `t`, cut, no fault | install | install | install | install | install | install |

- The control's H1a and H1b media are identical, block for block, once the
  cut left the new data block. In every other design they differ.
- The control's and B1's T3 media equal T3b's (checked block for block), so
  no rule over those bytes passes both. A1's differ, in the witness blocks.
- Violations in the run: eight. Control five (H1b, H2b, H3, H3b, T3), A1
  one (T3), B1 one (T3), A2s one (H1a*).

**Prediction misses.** The B2 T3 prediction was wrong. I predicted a
resurrection, because the mirror does not carry the epoch. The mirror holds
the *newest* tail, which is enough. Four predicates were also wrong in the
program, not in the design: H1a for A2s needed a witness-present variant;
H1c needed the first data block present; H3's report read the wrong
outcome; and the byte-identity check needed the data block present on both
sides, which is what an ordinary cut before the acknowledgement may leave.
Each was fixed and rerun, and no earlier count changed.

### 4.5 Rejected designs

Each rejected design with its shortest counterexample. Traces are from the
`F1`, `BFS` and `BFS2` runs. `BFS` is breadth first, so these are shortest at
the bound.

- **Control.** Acknowledged transaction 2, idle, OS crash, garbage on the
  descriptor: recovery stops at 1, acknowledged 2. Breadth first at
  `cmax = 2`, `kmax = 1`: 360 losses.
- **A1** (witness without epoch). Commit 2 and cut with its descriptor
  persisted and an image missing. Recovery discards 2 and advances to epoch
  1. Commit 2 again to the same position and cut with its images persisted
  and its descriptor not, which leaves the retired descriptor at the
  position. The newest tail slot becomes garbage or loses its write.
  Recovery reads the older tail, epoch 0, finds descriptor 2 whose images
  now match, and **accepts the retired descriptor**. Breadth first at
  `cmax = 2`, `kmax = 2`: 10 recoveries.
- **A2s** (witness in the payload flush). Commit 2 and a cut during the flush
  that did not return, with the witness persisted and the descriptor not:
  `refuse: accepted transaction missing 2`, **with no fault**. 3,906 false
  refusals in 49,285 states; 105 at the breadth-first bound. An ordinary cut
  becomes a refusal. A flush that returned cannot leave this state.
- **B1** (ring mirrored, tails not). Commits 2, 3 and 4, a checkpoint through
  4 with only its floor flush done, a cut, and a lost write on the newest
  tail slot: **loss of acknowledged 4, mixed homes**. Breadth first at
  `cmax = 2`, `kmax = 2`: the A1 sequence above, which accepts retired 2
  (558 recoveries).

### 4.6 Failures in at least two intervals

One history with a fault in each of two intervals. Runs `F2` (the accepted
policy) and `G2` (conditional):

| Run | Design | States | Loss of ack. | Retired | Mixed homes | Gap evidence | Window loss |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| F2 | control | 3,875,064 | 153,352 | 984 | 11,024 | 19,532 | 37,198 |
| F2 | A2 | 8,110,751 | **3,604** | - | **864** | 488 | 450 |
| F2 | B2 | not run | | | | | |
| F2 | P2 | killed for memory (exit 137), no result | | | | | |
| G2 | control | 2,227,800 | 65,444 | 984 | 152 | 9,024 | 9,778 |
| G2 | **A2** | 4,063,292 | - | - | - | - | - |
| G2 | B2 | not run | | | | | |
| G2 | **P2** | 68,084,237 | - | - | - | - | 119,962 |

**A2 under F2.** The [direct trace](#47-the-paired-histories-under-f2)
needs no checkpoint. Transaction 2 is acknowledged with `c = 1` and no
durable floor. The witness reverts. A cut at the fence leaves no new
witness or floor. The next fault removes a required image. Recovery
discards 2. The exhaustive run also reported loss after a cut before
the bump became durable, and mixed homes after two tail faults. That
exhaustive trace differs from the direct one. The verified facts of the
separate search trace (`lost:wit|lost:img`, `DATA_CHECK` mode): transaction 2
is committed, and a checkpoint through 2 is begun and interrupted at its first
step by **one** power loss. The tail still reads `k = 1, c = 1`, so no tail
records the checkpoint and `c` has not advanced. After that single power loss
the first fault reverts the witness `W0`. Recovery then **selected
transaction 2 for installation** and was interrupted at its second step, which
the search counts as before the witness-bump flush returned. The bytes after
that power loss show the new witness absent and the tail and homes unchanged.
The step table was not retained, so whether any home write had begun is not
claimed. The next fault removes the image, and recovery stops at 1 with 2
acknowledged. The exact flush state inside the interrupted checkpoint was not
retained, so only these facts are claimed. **A completed checkpoint
covering the discarded transaction would already have advanced `c`**, and a
covering floor would require refusal on a failed image. Neither is present in
the direct fence trace.
G2 excludes a second fault before a completed recovery.

A history with two faults in one interval was not run and is outside the
policy. **A refused group is not modelled across restarts**: the search ends
the history at a refusal.

### 4.7 The paired histories under F2

`pair67.py` builds the histories of [section 2.3](#23-the-same-bytes-under-two-faults)
in the model, with the predictions of `pred_pair.md` written first. The three
two-image histories (A2, B2, P2) give identical durable bytes in X and Y
and the action `discard` in both: **predictions matched**. The one-image P2
history cannot be built in the model, whose transactions have two images, so
it is reasoned from the rules.

| Check | Result |
| --- | --- |
| A2: X and Y durable blocks identical | yes. Action `discard` in both |
| B2: X and Y durable blocks identical | yes. Action `discard` in both |
| P2, two images: X and Y durable blocks identical | yes. Action `discard` in both |
| P2 ordinary cut, `D`, `D'`, `PAR`, both images missing | `discard` (predicted `discard`) |
| P2 ordinary cut, `D`, `D'`, `I2`, `PAR`, `I1` missing | `install` by rebuild |

**Floor reuse.** For the control rules, a recovery with no floor durable has
crash points at the flush steps 0, 2, 5 and 7: four flushes (fence, floor
record, homes, final tail). With a floor-2 record durable (`c = 1`, `k = 2`)
it has steps 0, 3 and 5: three flushes (fence, homes, final tail), and no new
floor record. That matches the prediction. A raised floor for a later
accepted transaction cannot be reached in the model.

### 4.8 Copy checks

`copy67.py` tests B2 and P2 copies with the predictions of `pred_pair.md`.

| Case | Outcome |
| --- | --- |
| B2 healthy pair | install |
| B2 primary descriptor lost | install |
| B2 mirror descriptor lost | install |
| B2 reused position, healthy | install |
| B2 current primary, stale mirror (lost write) | install |
| B2 stale primary, current mirror | install |
| P2 `D` lost, `D'` present | install |
| P2 `D'` lost, `D` present | install |
| B2 both copies stale | not run |

### 4.9 What was executed and what was reasoned

| Item | Status |
| --- | --- |
| F1, no-fault, F2, G2 on the listed designs | Executed [E], bounded as above |
| H1 to H4 traces, control, A1, A2, A2s, B1, B2 | Executed [D], predictions first |
| Paired histories under F2 for A2, B2, P2 with two images | Executed [D] |
| Paired history, P2 with one image | Reasoned [R] |
| P2 targeted traces H1 to H4 | Not run. P2 is covered by the exhaustive F1 and G2 runs |
| H5 to H7 | Reasoned from the rules and the exhaustive categories, no individual trace |
| Raised floor for a later accepted transaction | Reasoned [R]. The model cannot reach it |
| Counter reservations, resource budgets, distinct repeated-home versions | Not modelled |
| Torn ring, mirror or parity blocks | Not modelled; limit of the claim in section 4.1 |
| P2 under F2 | Started, killed for memory, no result |
| B2 under F2 and G2 | Not run |
| Designs with a third copy, or evidence written before the fence | Not evaluated |
| More than 3 commits or 2 crashes, more than one file, groups | Not run |

### 4.10 Bounds, assumptions, exclusions and reproduction

- **Exact bounds.** `R = 6` (`R = 10` for P2, as stated in the PR
  description), three data blocks, one file, `cmax = 3`, `kmax = 2`. It does
  not exercise a wrap with variable-length transactions, a transaction of 250
  images, or `J = 512`.
- **Assumptions.** Single group. Honest flushes except where stated. A
  fault is whole-block. Ring, mirror, parity and data blocks are not torn.
- **Exclusions.** Hybrid images. Added faults targeting homes. Other groups. The Q8 retention
  budget (the model retains every image). Two faults in one interval.
  Faults while running.
- **Tools.** Python 3.13.18, standard library only. No random seed: the
  search is exhaustive and deterministic. Python's hash randomization changes
  only which of several equal traces is printed.
- **Inputs.** Scratch files, sha256:

```text
a89627fd9a7824afe45b6d00617a7be5fd68f36a89cc8b941df74ccf3457b68d  q67.py
4e52ee61cfc33e322fad4f06abdfac5435c0cd070d9c0a567bf6a62ba3d1d517  drive67.py
74369d5cd53aa31b4e1b03f5f27ae55089cad11423638dba751ca77575033b5f  traces67.py
a7aa7102def86fcda7476219b4813c7da9289583fcea2073d3cadafcc6c42e8b  pair67.py
85320ec5d78d2b0d5bc4a5ba1da82872de9bae106442eef16aa53b8d01c4991b  copy67.py
487d2e2b2354a769d84e56cc8864df7a4154428fc56b457bf5bdf23b506ae5d7  addr_check.py
381ea0e6165fd37b75c33faf415e3446e9b03562aea4e4894af96f16581555b0  pricing.py
48c5e57e5bfc8cfc5fbdeb40f7194da696d2a2a07b633f5942fedd0748913a2a  pred67.md
0b610b4b6d5d9eaac1b8c61f1196fc6ca0f2c3f541abc7c262c2ec3c083b0bcb  pred_pair.md
399b1c37f3dd588f9c3a67d171e841c1e8c5acdb05b5bf727d36de8cebb4a5dd  mem2.py
166d204ae0faa1ecff52fe11c7dff05f9ea656305fae1ed9f2ddd8ce00290f09  xor2.py
```

**Changes to predicates and scripts, and what they invalidate.**

- `traces67.py`: the H1 and H2 cut predicates gained "new data block
  present", after the first run showed unequal media. The first output is
  not reported.
- `q67.py`: the `--gated` option (G2) was added after the F1 and F2 runs of
  the control and A2. **No copy of the pre-gating file was kept.** A rerun of
  the control and A2 `F1` with the current file reproduced every reported
  finding count and every refusal count, and the same set of categories, but
  **not the state totals**: 537,862 against 579,156 for the control, and
  952,743 against 1,022,767 for A2. The cause is unknown. The tables preserve
  the original totals. The original search space cannot be reproduced from
  this file. Matching findings do not establish equal coverage or equivalent
  predicates. The G2 totals come from the current file. The direct F2
  counterexamples stand independently of the state counts. Passing F2 alone
  would not establish the accepted policy over arbitrarily many restarts,
  while an F2 counterexample refutes it.
- `drive67.py`: `R = 10` for P2. Every other design uses `R = 6`.

**Commands.**

```text
python3 q67.py C0 --cmax 3 --kmax 2 --fmax 1 --label F1 --traces
python3 q67.py P2 --R 10 --cmax 3 --kmax 2 --fmax 1 --label F1 --traces
python3 q67.py A2 --cmax 3 --kmax 2 --fmax 2 --fint 1 --label F2 --traces
python3 q67.py A2 --cmax 3 --kmax 2 --fmax 2 --fint 1 --gated --label G2 --traces
python3 q67.py P2 --R 10 --cmax 3 --kmax 2 --fmax 2 --fint 1 --gated --label G2 --traces
python3 traces67.py
python3 pair67.py
python3 copy67.py
python3 addr_check.py
python3 pricing.py
```

The model is a model of the rules. It checks no code, because none exists,
and makes no claim about physical power loss or performance.

## 5. Pricing

Every figure below is derived from the guardrail rows. The deltas are
estimates until an implementation measures them, and none is a performance
claim. Counts are 4 KiB blocks. Flushes are *two-flush order / `DATA_CHECK`*.

### 5.1 Acknowledgement, per operation

| Operation | Control | A2 | B2 | P2 |
| --- | --- | --- | --- | --- |
| 4 KiB COW overwrite, `fsync` | 2/1, 20 KiB | 3/2, 24 KiB (+4) | 2/1, 36 KiB (+16) | 2/1, 28 KiB (+8) |
| 4 KiB COW overwrite, `fdatasync` | 2/1, 16 KiB | 3/2, 20 KiB (+4) | 2/1, 28 KiB (+12) | 2/1, 24 KiB (+8) |
| 128 KiB overwrite, sync | 2/1, 144 KiB | 3/2, 148 KiB (+4) | 2/1, 160 KiB (+16) | 2/1, 152 KiB (+8) |
| Rename, metadata only | 1/1, 16 KiB | 2/2, 20 KiB (+4) | 1/1, 32 KiB (+16) | 1/1, 24 KiB (+8) |

**Against the deterministic limits** (2/1 flushes and 20, 16, 144, 16 KiB):

- **A2 misses** the flush limit of every row and the byte limit of every row
  by 4 KiB.
- **P2 misses** the byte limit of every row, by 8 KiB, and meets every flush
  limit.
- **B2 misses** the byte limit of every row, by 16, 12, 16 and 16 KiB, and
  meets every flush limit.

**Timed limits.** The registered estimates use
`1 / (0.171 + 0.829 * f / 5)` for 4 KiB overwrites and
`1 / (0.308 + 0.692 * f / 5)` for rename, with `f` the flush count.
They ignore the effect of additional bytes.

### 5.2 Grouped commits

A group commit shares one transaction among `g` operations. The flush count
is shared. Bytes depend on data volume and which metadata images are shared.
For example, let eight overwrites of different blocks of one file share
three logged images. The control writes eight data blocks, a descriptor
and three images, or 48 KiB. Each caller waits for all the transaction's
serial flushes. The fractional counts below measure amortized work.

| Design | Flushes, 2F / `DC` | Bytes | Per operation: flushes | Per operation: bytes |
| --- | --- | --- | --- | --- |
| Control, `g = 1` | 2 / 1 | 20 KiB | 2 / 1 | 20 KiB |
| Control, `g = 8` | 2 / 1 | 48 KiB | 0.25 / 0.125 | 6 KiB |
| A2, `g = 8` | 3 / 2 | 52 KiB | 0.375 / 0.25 | 6.5 KiB |
| B2, `g = 8` | 2 / 1 | 64 KiB | 0.25 / 0.125 | 8 KiB |
| P2, `g = 8` | 2 / 1 | 56 KiB | 0.25 / 0.125 | 7 KiB |

A2's witness, and B2's and P2's copies and parity, are per transaction and
not per operation.

### 5.3 Checkpoint, `syncfs`, unmount and recovery

Tail writes and flushes, excluding the home blocks, which are the same for
every design. "Existing floor" means a durable floor already covers `t`.

| Phase | Control | A2 | B2 and P2 |
| --- | --- | --- | --- |
| Checkpoint, installing | 3 flushes, 2 tail writes | same | 3 flushes, 4 tail writes (+8 KiB) |
| `syncfs` and unmount | one checkpoint | same | the checkpoint above |
| Recovery installing, no floor durable | 4 flushes, 2 tail writes | **5** flushes, 3 writes | 4 flushes, 4 tail writes |
| Recovery installing, **existing floor** | **3** flushes, 1 tail write | **4** flushes, 2 writes | 3 flushes, 2 tail writes |
| Recovery with nothing to install | 2 flushes, 1 tail write | **3** flushes, 2 writes | 2 flushes, 2 tail writes |

The control's recovery counts are the model's crash points
([section 4.7](#47-the-paired-histories-under-f2)). The A2 and mirror rows
follow by adding the bump and the mirror writes.

### 5.4 Capacity, reads and memory

`J * N <= 65,536` holds for every candidate, because `J` keeps its meaning as
the number of blocks of the journal region. Each candidate subtracts its own
blocks from the ring.

**Writable recovery.** Let `Dmax = J - 2` be the external data count cap
in [section 5.5](#55-the-external-data-count-cap). Use
`4112 I + 64 T + 24 Dmax + P` bytes before allocator overhead. This reserves
a damage report for every possible external data check, even when the
logical ring is shorter. Include staged images and the transaction under
validation. For a given transaction count `T`, take
`I = min(250 T, R - h T)`, where `h = 3` for P2 and 1 otherwise.
Use the logical ring size per copy for B2. Maximize over integer
`1 <= T <= floor(R / (h + 1))`. The empty case retains no images.
The fixed allowance `P` equals the page count below times 4,096. These
estimates assume no reuse of the listed buffers.

| Design | Pages | Added over the control |
| --- | ---: | --- |
| Control | 6 | none |
| A2 | 8 | two witness pages. They could reuse the tail pages, since only decoded fields are kept |
| B2 | 9 | two mirror tail pages and one page to compare copies |
| P2 | 10 | two mirror tail pages, a parity accumulator and a scratch page for the rebuilt image |

**Arithmetic at `J = 512`** (`24 Dmax = 24 * 510 = 12,240` for every design):

| Design | `R`, `I`, `T` | `4112 I` | `64 T` | `24 Dmax` | `P` | Total |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Control | 510, 507, 3 | 2,084,784 | 192 | 12,240 | 24,576 | 2,121,792 |
| A2 | 508, 505, 3 | 2,076,560 | 192 | 12,240 | 32,768 | 2,121,760 |
| B2, per copy | 254, 252, 2 | 1,036,224 | 128 | 12,240 | 36,864 | 1,085,456 |
| P2 | 508, 500, 2 | 2,056,000 | 128 | 12,240 | 40,960 | 2,109,328 |

The twelve rows below recompute the bound for each `J` with the scratch script `mem2.py` (Python 3.13.18, no arguments, no input files, prints one line per `J` and design).
Values are rounded to the nearest hundredth of a MiB. Reserve in bytes using
the formula above. At `J = 1,024` the transaction counts are 5, 5, 3 and 5,
and at `J = 65,536` they are 262, 262, 131 and 260.

| `J` | Design | Ring `R` | Two maximal fit | Most images `I` | Working memory bound (approx.) | Tail and evidence blocks | Ring reads at most |
| ---: | --- | ---: | --- | ---: | ---: | ---: | ---: |
| 512 | control | 510 | yes | 507 | 2.02 MiB | 2 | 510 |
| 512 | A2 | 508 | yes | 505 | 2.02 MiB | 4 | 508 |
| 512 | B2 | 254 per copy | **no** | 252 | 1.04 MiB | 4 | 508 |
| 512 | P2 | 508 | yes | 500 | 2.01 MiB | 4 | 508 |
| 1,024 | control | 1,022 | yes | 1,017 | 4.04 MiB | 2 | 1,022 |
| 1,024 | A2 | 1,020 | yes | 1,015 | 4.04 MiB | 4 | 1,020 |
| 1,024 | B2 | 510 per copy | yes | 507 | 2.05 MiB | 4 | 1,020 |
| 1,024 | P2 | 1,020 | yes | 1,005 | 4.00 MiB | 4 | 1,020 |
| 65,536 | control | 65,534 | yes | 65,272 | 257.50 MiB | 2 | 65,534 |
| 65,536 | A2 | 65,532 | yes | 65,270 | 257.50 MiB | 4 | 65,532 |
| 65,536 | B2 | 32,766 per copy | yes | 32,635 | 129.52 MiB | 4 | 65,532 |
| 65,536 | P2 | 65,532 | yes | 64,752 | 255.48 MiB | 4 | 65,532 |

- **Tail and evidence blocks** counts two tails and two witnesses (A2) or two
  tails and two mirror tails (B2, P2). **Header reads** (the volume header and
  anchor) are the same for every design and are not in these columns.
- **Redundant reads.** B2 reads up to `2 R_copy` ring blocks, which is
  `J - 4` for even `J` and `J - 5` for odd `J`. P2 counts `D'` and `PAR`
  inside its ring. The limits include end probes and lookahead, reusing
  results from positions already read. Summary home I/O remains separate.
- **Repair traffic.** A2 adds one 4 KiB witness bump per writable recovery.
  B2 and P2 add one 4 KiB mirror write per tail publication.
- **Diagnostics.** Apply the [diagnostic rules](format1.md#recovery-bounds)
  separately. Use up to `48 * min(256, Dmax)` bytes per transaction for
  pending external checks and `24 Dmax` bytes per group for damage reports,
  plus image and transaction records and the necessary buffers. A2 adds two
  64-byte witness records. Include comparison or reconstruction buffers for
  B2 and P2 as needed. The hybrid binding allowance remains open.

### 5.5 The external data count cap

The recovery rule that refuses when "the data counts of the transactions read
so far exceed `J - 2`" bounds the external `DATA_CHECK` data blocks that
recovery may verify. It is separate from the logical ring capacity `R` and
from the physical blocks of the ring. **This paper keeps the cap at `J - 2`
for every candidate.** The reason: the 512 MiB ceiling counts the journal
reads and the data reads under `J * N <= 65,536`, and both limits are stated
in `J`, the size of the journal region. For B2 the logical ring is shorter,
so the cap is reached less often than a limit stated on `R_copy`, and
lowering it would reduce the data a transaction may name with no gain under
the ceiling. A candidate's ring reads are at most `J - 4`, so the sum stays
within `(J - 4) + (J - 2)` blocks per group. At `J = 512`, B2 has room for 254 logical ring positions but up to 510
external checks, and at `J = 65,536` the damage-report reservation exceeds
`24 R_copy` by 786,432 bytes, which the table above includes. This is a
proposal for the owner. It is not a threshold change.

### 5.6 Ceilings

- **512 MiB read ceiling.** Before fixed journal reads, the control has
  at most `2 J - 4` ring and data reads per group. A2, B2 and P2 have at
  most `2 J - 6`. The corresponding volume bounds are 131,068 and 131,066
  blocks. Including the two or four fixed tail and evidence reads per group
  gives at most `N * (2 J - 2) <= 131,070` blocks, about 511.99 MiB, for
  every design. Volume header, anchor and summary I/O are separate.
- **256 MiB pin ceiling.** It applies to image pages. At `J = 65,536`
  these use at most about 254.97 MiB (control), 254.96 (A2), 127.48 (B2)
  and 252.94 (P2). Total writable working memory includes records, reports
  and fixed pages. Diagnostics have separate accounting. Both ceilings hold.

## Recommendation

### Under the accepted policy

No tested candidate meets the accepted policy. The negative result is the
finding, and it does not depend on the ranking below. **No candidate is
recommended for approval under the accepted policy.** The owner may:

1. accept a conditional guarantee such as G2, with the limit that two faults
   with no completed recovery between them are outside it;
2. investigate a design under the accepted policy, including what happens
   after further interruptions even if a third copy survives two faults, or
3. leave Q6 open.

The tested designs do not meet at once: the control's flush count, the
control's bytes, survival of one fault, and survival of a second fault in the
next interval after a recovery cut before it wrote. This is a tested result,
not a proof of a lower bound.

### Conditional ranking, only if the owner adopts G2

This ranking is conditional and uses G2 results. It is not a ranking under
the accepted policy.

1. **A2**, on evidence. Both F1 runs and the G2 run reported no violations
   within their respective bounds. The original F1 state total could not be
   reproduced. A2 has the smallest layout change and adds no ring position
   that file content can occupy. It costs one extra flush per commit and
   misses every deterministic flush row.
2. **P2**, on cost: it keeps every flush row and the one-flush `DATA_CHECK`
   order, at +8 KiB per commit. Its G2 run reported no Q6 loss, retired return or
   mixed homes in 68,084,237 states, with 119,962 external window losses.
   P2 changes the ring layout, position arithmetic, floor range and space
   per transaction. It has no targeted H1 to H4 traces. Its F2 search did
   not finish.
3. **B2**: the largest byte cost, half the ring, and it fails the
   two-maximal-transaction rule at `J = 512`. It has no G2 run.

Rejected: A1, A2s, B1 ([rejected designs](#45-rejected-designs)).

### The fallback table

There is one fallback table: the [Q7 table](#34-q7-the-tail-fallback-policy-for-each-candidate)
in section 3.4. It covers the control, A2 and the mirrored-tail candidates,
including the witness epoch jump, the active floor and the mirrored tails.
The owner has not approved it.

### Remaining counterexamples

- Two faults in two intervals with the first recovery cut before it wrote:
  loss of acknowledged history for A2 (exhaustive), and for B2 and P2 by the
  direct paired trace.
- A refused group stays unprotected, and faults accumulate across restarts.
  The model does not cover it.
- The newest acknowledged `DATA_CHECK` transaction after damage to external
  data stays the documented window for the control, B2 and P2.
- Hybrid: nothing here makes hybrid safe.
- Not run: B2 under F2 and G2, P2 under F2, more than three commits, grouped
  transactions, wrap with variable-length transactions, `J = 512`, torn
  ring blocks.

### Owner decisions

1. **The policy gap.** Accept G2 as the guarantee, ask for a design that
   survives F2, or leave Q6 open. This paper changes no policy.
2. **Mechanism for Q6**, if G2 is accepted: A2, P2, B2 or none yet.
3. **Guardrail amendment.** A2 needs the flush rows relaxed and the byte rows
   raised by 4 KiB. P2 needs the byte rows raised by 8 KiB. B2 needs 12 to 16
   KiB. This paper edits no threshold.
4. **Q7 policy.** Accept or amend the table in section 3.4.
5. **`DATA_CHECK` window.** Keep the documented window, or accept that A2
   closes it for acknowledged transactions.
6. **Capacity and the data cap.** A2 and P2: `J` counts the new blocks,
   `R = J - 4`. B2: raise the minimum `J` to 1,008 or cut the largest
   transaction. Keep the external data cap at `J - 2`, or change it.
7. **Copy identity**, if redundancy is chosen: the logical copy convention
   or physical resealing with a canonical identity ([section 3.6](#36-identity-of-copies)).
8. **Evidence still wanted before approval.** Targeted P2 traces, B2 under
   F2 and G2, P2 under F2, torn ring blocks and larger bounds.
9. **Hybrid.** Stays disabled; its requirements are unchanged.

### Layout fields affected

All of them provisional until the freeze. None is encoded anywhere.

| Field | A2 | B2 | P2 |
| --- | --- | --- | --- |
| Journal region size and `R` | `R = J - 4` | `R = floor((J - 4) / 2)` per copy | `R = J - 4` |
| Tail slots | unchanged | two mirror slots `TM`, `TM2` | the same |
| Witness blocks `W0`, `W1`, record, checksum, epoch rule | new | none | none |
| Descriptor position arithmetic | unchanged | mirror offset | `n + 3` positions, `D'` at `pos + 1` |
| Parity block and entry-checksum use | none | none | new |
| Envelope address rule for copies | none | logical convention or resealing | the same |
| Install floor range `c < a <= c + floor(R / L)` | `L = 2` | `L = 2` | `L = 4` |
| Header probe | counts witness blocks | counts mirrors | counts mirrors |
| Codec vectors | witness vectors | mirror vectors | parity and mirror vectors |

No decision is recorded here. META1, META2a and the freeze stay open.
