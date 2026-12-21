# AFS-FORMAT1 · Q6 and Q7 decision paper

**Evaluation and recommendation, 2026-12-21. Nothing here is approved.**
This paper answers the evaluation that the [work checklist](TODO.md)
registers for [Q6](format1.md#open-review-items) (journal damage after
acknowledgement) and [Q7](format1.md#open-review-items) (tail fallback). The
owner chooses the mechanism and the fallback policy. Q6 mechanism approval,
Q7 approval, hybrid eligibility, META1, META2a and the format freeze stay
open. No encoder, decoder, mount path, test or CI job implements anything
below. Every program ran in a scratch directory outside the checkout, and
the repository gains no code, dependency or legacy-format change. No
threshold in the [guardrails](format1.md#performance-guardrails) moves.

**Question.** What is the least costly design that preserves acknowledged
journal history, keeps retired history from returning and avoids mixed homes
under the agreed failures, while ordinary crashes stay recoverable?

**Short answer.** Three designs meet the contract in the bounded model, and
none meets every deterministic limit. A2 and P2 were checked under the
repair-gated rule of [section 1.1](#11-fault-model). B2 was checked with one
fault in all, and its repair-gated run was not made. They differ in what they spend:

| Design | Spends | Misses |
| --- | --- | --- |
| A2, a commit witness with an epoch rule | one serial flush and 4 KiB per commit, two blocks per group | every flush row, and the byte rows by 4 KiB |
| P2, a second descriptor and an XOR parity block per transaction, with a mirrored tail | 8 KiB per commit, a larger ring layout | the byte rows by 8 KiB; keeps every flush row |
| B2, every ring block and tail written twice | 12 to 16 KiB per commit and half the ring | the byte rows by 12 to 16 KiB, and the two-maximal-transaction rule at `J = 512` |

Designs that look cheaper fail in the model with a shortest counterexample
([rejected designs](#45-rejected-designs)). So the result is a tradeoff for the
owner ([recommendation](#recommendation)), not a design that satisfies both
the contract and the deterministic limits.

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

- any number of ordinary power cuts and torn persistence: of the writes
  pending at a cut, any subset persists, and a 4 KiB tail or witness block
  may tear to an invalid block;
- kernel crashes with cache-visible writes, where the cache survives;
- honest flushes: a flush that returns made every earlier write durable;
- lost replies after durability: the write finished, the caller never knew;
- failed flushes with uncertain persistence: recovery sees any subset;
- repeated interrupted recovery, with a crash at any flush boundary of
  recovery itself.

**Added fault.** One ring block or one tail slot becomes garbage, or reverts
to its previous durable content (a lost write), **per restart interval**.
Evidence blocks and copies, meaning the witness blocks, mirror ring blocks,
parity blocks and mirror tail slots a candidate adds, are under the same
fault. They count as ring blocks or tail slots. Damage to homes is detected
by C1 to C3 and FSCK, and damage to file data is the data-check window or
`EIO`. Neither is part of Q6 ([journal damage after acknowledgement](format1.md#journal-damage-after-acknowledgement)).

**When an interval begins and ends.** An interval begins at a crash, power
cut or kernel crash, and the fault may strike any block while the device is
down. It ends at the next crash. The fault lands after the last flush of
the interval returned and before recovery reads the first block. A crash
during recovery, at any flush boundary, ends the interval and begins the
next, so a history with `m` crashes has at most `m` faults. The `F2` runs
follow this rule. The `G2` runs follow the stricter rule below.

**Failure independence required.**

1. The fault damages one 4 KiB block. A candidate must place a block and its
   copy, or evidence and the item it covers, in different blocks that no
   single fault shares. A fault never damages a block and its copy
   together.
2. A fault is independent of an earlier fault once the repair that earlier
   fault required is durable. This is *protection restored*.
3. **An old fault can still be visible at the next restart.** A fault of
   interval *i* remains in the bytes. If recovery of interval *i* crashes
   before its repair is durable, interval *i + 1* starts with the old fault
   still present. A second fault in interval *i + 1* then hits a design
   with one surviving copy. The per-interval rule alone does not exclude
   this history, and **a design with one surviving copy can lose acknowledged
   history on it.** The model shows it for A2. The P2 run under the same rule did not finish
(out of memory), so for P2 the claim is reasoned
   ([two faults before repair](#46-failures-in-at-least-two-intervals)). The contract therefore
   adds: the guarantee holds for faults separated by a completed repair.
   Faults in two intervals with no completed repair between them are
   outside the guarantee. A refused group stays unprotected, because a
   refusal writes nothing, so faults can accumulate on it across restarts.
   The owner decides whether to accept this limit ([owner decisions](#owner-decisions)).

**Protection restored, and when reuse or writer admission is safe.**

| Candidate | Protection restored when | Ring reuse and writer admission |
| --- | --- | --- |
| Control (PR #40 rules) | never; no redundancy | After the final recovery tail's flush returns, as today |
| A2 | the witness-bump flush of recovery returns, or, in normal operation, the witness flush of the next commit | After the final recovery tail's flush returns. The witness bump precedes it |
| B2, P2 | the final recovery tail and its mirror are durable. Items of installed transactions need no protection, because nothing uncovered remains in the ring | After the final recovery tail's flush returns |

### 1.2 Outcome requirements

1. **Ordinary crash.** With adequate resources and honest flushes, an
   ordinary crash yields a usable state: install, discard of an
   unacknowledged newest transaction, or end of the ring. **Every false
   refusal is counted**, and the target is zero.
2. **Added fault.** Either a valid recovery that preserves every
   acknowledged transaction, or a specific, evidence-preserving refusal
   before any write.
3. **Never:** a silent rollback of acknowledged history, a retired
   transaction returning, mixed homes (homes of two different states), or
   replay across an unverified gap. A search past a gap may supply evidence
   for a refusal and never authority to replay across it.
4. **Two kinds of failure stay apart.** A typed *preflight* refusal, with
   zero writes and flushes, differs from an I/O failure after the first
   mutation.

### 1.3 What the candidates preserve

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
history, and no recovery rule may use it. The table separates what recovery
can read from what it must decide.

### 2.1 Paired histories

`t` is the newest transaction. "Allowed" is what the contract allows for
that history.

| Case | History X: ordinary cut | History Y: acknowledged, then a fault | Bytes recovery reads | Allowed for X | Allowed for Y | Shared |
| --- | --- | --- | --- | --- | --- | --- |
| **H1** missing newest descriptor | Cut during the commit flush, before the acknowledgement. Images and data persisted, the descriptor did not | Acknowledged, then a lost write removed the descriptor | Identical: images and data present, descriptor position empty | install, discard or end | install or refuse | **None.** `end` is allowed for X and forbidden for Y |
| H1c | Complete commit, the reply lost | | descriptor, images, data | install | install | install |
| **H2** missing newest image | Cut before the acknowledgement, one image missing | Acknowledged, one image lost | Identical | install, discard or end | install or refuse | **None** |
| **H3** missing middle descriptor | Not producible: the writer issues `t + 2` only after `t + 1`'s flush returns | `t + 1` lost, valid `t + 2` present | Descriptor `t + 2` valid at its expected position, `t + 1` absent | none | refuse | refuse. Evidence beyond the gap may justify the refusal and never authorizes replay across it |
| **H4** T3 | Recovery discarded `t`, retired by epoch `e + 1`. New `t'` reuses the position. Cut before `t'`'s descriptor. The newest tail slot reverts | | older tail (epoch `e`) selected, `t` at its expected position with epoch `e`, data check passes | end before `t` | not applicable | **end** |
| **H4** T3b | | Acknowledged `t`, power cut, newest tail slot never published | The same bytes as T3 under the older tail | not applicable | install | **None**, so the control cannot pass both |
| H5 | Ordinary tear of the newer slot during a publication | A lost write reverts the sole older slot | Older tail two publications old, a larger current-epoch sequence at its next position | the older tail and the scan | refuse | refuse |
| H6 | not applicable | A lost write reverts the stale slot, latest intact | Latest valid `k`, stale slot holds `k - 3` | not applicable | use the latest, which is authentic, or refuse typed | use the latest, or refuse typed |
| H7a | | Latest tail lost after reuse, later epoch visible | A later-epoch descriptor at a reused position | | refuse | refuse: future epoch |
| H7b | | Latest tail lost after reuse, nothing later visible | Older tail, valid history from it, no sign of the loss | the older tail | refuse or install the true state | **None** without extra evidence |

H1 and H2 share their bytes in the control: the scratch run
`traces67.py` confirms that the media of the cut and of the acknowledged
loss are identical, block for block, once the cut left the data block that
the acknowledged history had. The checksum of the descriptor, the pair
check and the chain all say "valid or absent". The loss and the cut are
only separated by something recovery can read that an ordinary cut cannot
produce.

### 2.2 Why the obvious fixes leave gaps

| Fix | What it leaves |
| --- | --- |
| Checksums on each block | A missing block has no checksum. Absence is the ambiguity |
| Stricter pair checks on the tails | They check slots against each other. H4 has two valid slots and a consistent pair |
| A second descriptor alone, with no copy of the images | An image lost. "A second copy of each descriptor alone does not protect a missing image" ([Q6](format1.md#journal-damage-after-acknowledgement)) |
| Scanning farther | The scan can only find a descriptor *beyond* the gap, as evidence. It refuses H3 but cannot tell H1: nothing lies beyond the newest transaction. A scan reads file bytes in hybrid rings |
| Mirroring the ring but not the tails (B1) | Every ring item is covered, and the tail loss of H4, H5 and H7b is not |

**What separates indistinguishable histories.** Two routes, and only two
were found:

1. **An ordering barrier.** Evidence written after the payload flush and
   before the acknowledgement, which an ordinary cut cannot produce while
   the payload is incomplete. This costs one more serial durability step.
2. **Redundancy.** Any single missing item is reconstructible, so history
   Y recovers to *install* and the ambiguity is gone. A cut leaves at most
   one missing item too, and recovery installs or discards by the same
   rules as before. This costs bytes and no flush, and the tail needs it
   too.

Evidence in the *same* flush as the payload does not separate them: any
subset of one flush may persist, so the evidence alone can be durable while
the payload is not. That is a false refusal on an ordinary crash
([A2s](#45-rejected-designs)).

## 3. Candidates

All candidates keep the tail slots A and B, the descriptor and image
formats, the chain, R2 and F1, and the recovery phases. Write order is
"data, then journal, as in the control" unless stated. The control is the
rules of [PR #40](https://github.com/umutdenizbalkan/AstraFS/pull/40)
(`C0` in the scratch runs).

### 3.1 A: independent durable commit evidence

**A2, recommended form of A.**

- **Placement.** Two witness blocks `W0` and `W1`, in the journal region
  outside the ring and outside the tail slots. The ring shrinks to
  `R = J - 4`.
- **Content.** Envelope, then witness sequence `w`, epoch `e`, and the C2
  checksum of descriptor `w` (its identity). The envelope's C1 and C2
  cover it.
- **Covered range.** Every transaction with sequence `<= w`, at epoch `e`,
  is *mandatory*. Recovery refuses if one of them is missing, or fails
  its images. The floor `a` of the tail keeps its meaning.
- **Binding.** The witness names descriptor `w` by checksum and carries the
  epoch. A witness never authorizes a transaction that fails its own checks.
  The model checks only the sequence and the epoch. The identity field is a
  proposal, and no model result depends on it.
- **Ordering.** Commit: payload flush, then write the witness to the slot
  that does **not** hold the newest valid witness, flush, then acknowledge.
  The slot choice leaves the previous valid witness durable until the new
  one is. With `DATA_CHECK` the payload flush is one flush, so the commit
  takes two. With two-flush order the commit takes three.
- **Expiry.** A witness at epoch `e` expires when the tail epoch passes it.
  A witness with epoch below the tail's is ignored.
- **Overwrite.** Alternating slots overwrite the older witness only.
- **Recovery epoch rule.** After the fence, a writable recovery writes the
  witness `(last accepted, e + 1)` to the lower slot and flushes it, before
  the floor record and the final tail. Then:
  - witness epoch `= e + 1`: recovery was in progress. Accept only
    sequences `<= w`. History beyond `w` is retired;
  - witness epoch `> e + 1`: refuse, "witness epoch jump";
  - witness epoch `< e`: ignored.
- **Missing, torn, stale, reverted witness.** A missing or torn witness
  covers nothing. Protection returns at the next witness write. A reverted
  witness is a stale witness: it covers less than the truth. In both cases
  the ring rules of the control still hold, and a second fault is needed
  to lose history ([two faults before repair](#46-failures-in-at-least-two-intervals)).
- **Witness sharing the payload flush, arbitrary subsets.** Rejected
  ([A2s](#45-rejected-designs)): the witness may persist without the payload.

**A1** is A2 without the epoch rule: the witness holds a sequence only.
It fails on retired history ([rejected designs](#45-rejected-designs)).

**The data-check window.** In the model A2 shows no loss in the documented
window: the witness makes the newest acknowledged `DATA_CHECK` transaction
mandatory, so damaged external data installs with `EIO` and does not
discard. The owner's window decision is not changed here.

### 3.2 B: redundancy

**B2 (two copies of everything).**

- **Replicated.** Every descriptor and image, written to the ring and to a
  mirror ring at a fixed offset; every tail publication, written to the
  tail slot and to a mirror tail slot of the same parity (`TM` for even
  `k`, `TM2` for odd `k`).
- **Placement.** Ring `R_copy = (J - 4) / 2` per copy, tails and mirror
  tails at the front. Copies are in different blocks that one fault never
  shares.
- **Ordering.** Both copies in the **same flush** as the original. No extra
  serial step. Any subset of the pair may persist.
- **Conflict detection.** Tail copies of the same `k` must be identical,
  else refuse "tail copies differ". A copy of `k - 1` must satisfy the pair
  predicate. Older stale copies are ordinary partial persistence and are
  ignored. For ring items, a block valid in one copy and absent or invalid
  in the other is not repaired: the valid copy is used, and the damaged
  one stays until its position is reused.
- **Authoritative choice.** The copy that passes the checks. Two valid,
  different copies of one tail refuse.
- **Repair.** During a writable recovery the accepted transactions are
  installed from the valid copy. The final recovery tail and its mirror are
  written together. A repeated recovery repeats the decision.
- **Capacity.** The ring halves. At `J = 512`, `R_copy = 254`, so two
  maximal transactions (502 blocks) do **not** fit, which breaks
  [the rule](format1.md#budgets) that the ring holds two maximal
  transactions because `J >= 512`.

The first attempt, **B1**, mirrored the ring and left the tails alone. It
fails on tail loss ([rejected designs](#45-rejected-designs)). B2's first form
had one mirror tail block. It refused after an ordinary tear of the newest
publication, because the tear destroyed the previous copy. Two mirror
blocks, one per parity, fixed it.

### 3.3 A combined candidate: P2

**P2** is cheaper than B2 and needs no extra flush.

- **Ring layout per transaction** with `n` images: `[D, D', I1 … In, PAR]`.
  `D'` is a second copy of the descriptor at the next position, and `PAR` is
  the XOR of the images, closing a transaction with `n + 3` positions.
  Position arithmetic: the next descriptor is at `pos + n + 3`.
- **Rebuild.** One missing or failed image is rebuilt from `PAR` only when
  every other image of the transaction passes and the rebuilt image matches
  its descriptor entry's checksum. Two bad blocks of one transaction
  refuse, exactly as in the control.
- **Descriptor.** Either copy that passes the checks is used. A valid
  `D` and `D'` that differ refuse.
- **Tails.** Mirrored as in B2: `TM` and `TM2`, same flush.
- **Ordering.** One payload flush, as in the control. No extra step.
- **Capacity.** `R = J - 4`. The largest transaction takes
  `250 + 3 = 253` positions, so two maximal transactions (506) fit in 508
  at `J = 512`.
- **Cost.** `D'` and `PAR` add 8 KiB to every commit.

### 3.4 Q7: the tail fallback policy for each candidate

The mirror-tail candidates use *top `k` across four slots*. "Pair" means the
strict [transition table](format1.md#adjacent-publications) predicate.

| State | Control | A2 | B2 and P2 |
| --- | --- | --- | --- |
| Initial format (`k = 1` in slot B, A zero) | Accept | Accept. No witness yet means no coverage | Accept. Format also writes `TM2` with the same bytes |
| One valid slot | Accept as the sole tail. **It cannot prove that no newer tail existed** | Accept. The witness and the ring must agree: witness epoch above the tail's means "recovery in progress", accept only `<= w`; a mandatory transaction missing refuses | The newest copy among four slots. A torn or reverted slot leaves its mirror |
| Both slots unusable | Refuse, "no valid tail" | Refuse | Refuse when all four are unusable |
| Adjacent pair | Accept the newer slot | Same | Same |
| Contradictory pair | Refuse, "tail pair" | Same | Refuse "tail pair" or "tail copies differ" |
| Reverted or missing newest publication | Not detectable. Silent rollback or loss (H4, H5, H7b) | Detectable when it matters: witness epoch above the tail's accepts only `<= w`, so the retired `t` stays out; a reused position with a larger sequence refuses "accepted transaction missing" | The mirror holds the newest. No resurrection in the model |
| Reverted stale slot, latest intact | Refuse, "tail pair" (an evidence-preserving refusal, with an intact selected slot) | Same refusal | The stale copy is ignored if it is older than `k - 1`: recovers |
| Active floor | `c < a <= c + floor(R / 2)`, else refuse | Same, with the smaller ring. `max(a, w)` is the mandatory coverage | `c < a <= c + floor(R / L)`, where `L` is the smallest transaction (2 for B2, 4 for P2) |

**Ordering from classification to writer admission, for A2.**

1. *Phase 1, read only.* Read the tails and the witnesses, then the ring.
   Classify. A refusal writes and flushes nothing.
2. *Fence.* One flush, before the first write.
3. *Witness bump.* Write `(last, e + 1)` to the lower slot, flush. The older
   valid witness stays durable until this flush returns.
4. *Floor record*, if installing, then flush.
5. *Homes*, then flush.
6. *Final recovery tail*, epoch `e + 1`, then flush.
7. *Reuse and writer admission* after step 6 returns.

B2 and P2 are the same without step 3, and every tail write in steps 4 and
6 also writes its mirror in the same flush.

**Failure kinds.** Phase 1 and the resource reservation come before the
fence, so a refusal there is a typed preflight refusal with zero writes and
zero flushes. The first write is the witness bump (A2) or the floor
record (B2, P2). An I/O failure after that write is an I/O failure after
mutation, and a repeated recovery repeats the decision from the bytes.

**Cases the owner asked for, A2 (B2 and P2 in parentheses).**

| Case | Behaviour |
| --- | --- |
| No-install recovery | Fence, bump, final tail. Three flushes (two) |
| Repeated home | The next recovery sees witness epoch `e + 1` and accepts `<= w` again. It installs the same retained images ([Q8](format1.md#recovery-bounds)) |
| Raised floor | A floor record above the first, within the range check, covers more. A stale lower floor loses to the higher `k` |
| Crash after repair | Epoch `e + 1` is in the tail and the witness: normal |
| Exhaustion before the fence | Typed resource error. Zero writes and flushes: the bump is after the fence |
| Preserving the old recovery path | The newest witness is never overwritten (alternating slots). The older tail slot is overwritten only by the next publication. Recovery of a half-finished sequence therefore still finds either the old or the new evidence, and never neither (B2, P2: the mirror) |

### 3.5 Hybrid stays disabled

Hybrid remains off ([raw hybrid images](format1.md#raw-hybrid-images-at-the-expected-cursor)).
This paper approves nothing about it. What each design assumes:

- **R = 510 wrap.** A variable-length hybrid ring can bring the expected
  cursor to a position that holds a raw kind-2 image. That is a read at the
  *expected cursor*, at the one position the tail names. It is **not** a
  scan beyond a gap, which reads positions the tail does not name. The
  control already reads the cursor position and must treat file bytes as
  untrusted.
- **A2** adds two reads at fixed addresses that file content never
  reaches. It adds no ring position that file content can occupy.
- **B2** reads the mirror ring at a fixed offset from the cursor, so a raw
  image can sit at the mirrored cursor as well. It doubles the exposed
  positions and halves the ring, so wraps come twice as often.
- **P2** reads `D'` at the next position and `PAR` at the end of a
  transaction whose length comes from `D`. Both are positions that file
  content can occupy in a hybrid ring. Parity over raw file images mixes
  untrusted bytes into a rebuild. It works only if the rebuilt block
  matches a checksum the descriptor holds.
- **Descriptor positions.** The control, A2 and B2 assume fixed descriptor
  positions given by the chain. P2 also fixes `D'` at `pos + 1`.
- **Rule for all.** Arbitrary file bytes are never authority. A cursor read
  accepts a block only when it passes C2, the envelope, the epoch and the
  chain, as for a descriptor. A block that fails ends the scan. The
  diagnostic state for hybrid binding remains the open item named in
  [diagnostics](format1.md#recovery-bounds): a diagnostic that cannot bound
  the mapping-image state must retain the mapping images or refuse hybrid
  transactions. None of A2, B2 or P2 bounds it. A2 adds none to it.

## 4. Evidence

### 4.1 Method

An exhaustive search over a bounded state machine in Python 3.13.18,
written in scratch and not committed. The state is the media (durable,
cache, previous durable content), the writer's memory, the acknowledged
history and the set of retired descriptor identities. A power cut keeps any
subset of the pending writes, and tail, witness and home blocks may tear to
an invalid block. Ring, mirror and data blocks are not torn in the model:
a tear there is the same as a lost write. A kernel crash keeps the cache.
A fault is allowed only while the device is down.

- **Volume.** One group, a ring of six positions (ten for P2, which takes
  five positions per transaction), three data blocks, one file, modes
  two-flush and `DATA_CHECK`.
- **Bounds.** At most 3 commits, 2 crashes (`cmax = 3`, `kmax = 2`), and
  `fmax` faults in all, with `fint = 1` fault per interval.
  - `F1`: `fmax = 1`.
  - `F2`: `fmax = 2`, one per interval, an interval ending at every crash.
  - `G2`: `fmax = 2`, repair gated: a second fault is allowed only after a
    completed recovery.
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
  equivalence between designs, and no row of the tables below claims it.

**Coverage of the requested cases.** Both commit orders (modes `2F` and
`DC`); a crash before every flush of a commit, checkpoint and recovery,
which covers partial home installation and every new publication; power
cuts keeping any subset of the pending writes, and an OS crash that keeps
the cache, either of which can follow the other within `kmax = 2`; losing
the protection itself (witness, mirror, parity and mirror tail faults);
ring wrap and reuse (a ring of six positions holds two transactions, so
three commits reuse a position); two intervals, and an interruption before
the repair is restored, in `F2` against `G2`.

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
            if installing: floor record; flush
                           homes; flush
            final tail, epoch e + 1 [+ mirror]; flush
```

### 4.2 The control reproduces the known failures

`F1` on the control (579,156 states). Counts of recoveries:

| Check | Count |
| --- | ---: |
| Loss of acknowledged | 15,716 |
| Mixed or wrong homes | 168 |
| Retired transaction returns | 50 |
| Gap evidence | 2,288 |
| Loss in the documented window | 2,324 |

The shortest losses: `desc` or `img` garbage or lost after one acknowledged
commit and one crash; a lost newest tail slot after three commits and a
checkpoint. The control had no false refusal without a fault in any run.

### 4.3 Results

All runs: `cmax = 3`, `kmax = 2`, one file, modes `2F` and `DC`, tail faults
on. A dash means zero. The first group has no fault and counts false
refusals.

| Run | Design | States | False refusals | Loss of ack. | Retired returns | Mixed homes | Resurrection | Window loss |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| no fault | control | 21,500 | - | n/a | n/a | n/a | n/a | n/a |
| no fault | A1 | 28,864 | - | n/a | n/a | n/a | n/a | n/a |
| no fault | A2 | 32,184 | - | n/a | n/a | n/a | n/a | n/a |
| no fault | **A2s** | 49,285 | **3,906** | n/a | n/a | n/a | n/a | n/a |
| no fault | B1 | 291,558 | - | n/a | n/a | n/a | n/a | n/a |
| no fault | B2 | 467,464 | - | n/a | n/a | n/a | n/a | n/a |
| no fault | P2 | 213,067 | - | n/a | n/a | n/a | n/a | n/a |
| F1 | control | 579,156 | - | **15,716** | **50** | **168** | - | 2,324 |
| F1 | A1 | 888,228 | - | - | **50** | - | - | - |
| F1 | **A2** | 1,022,767 | - | - | - | - | - | - |
| F1 | A2s | 1,579,235 | **3,906** | - | **100** | - | - | - |
| F1 | B1 | 12,214,399 | - | **384** | **2,790** | **384** | - | 12,892 |
| F1 | B2 | 23,737,055 | - | - | - | - | - | 22,304 |
| F1 | **P2** | 10,000,428 | - | - | - | - | - | 11,624 |

The *loss in the documented window* column is the
[DATA_CHECK window](format1.md#data-check-commits) of data damaged after
the acknowledgement. It is a documented outcome and unchanged by the
candidates that do not close it (the control, B1, B2, P2). A2 shows none
because its witness makes the newest acknowledged transaction mandatory,
and `DATA_CHECK` costs it a second flush.

The F1 runs also count refusals, the allowed evidence-preserving outcome
under a fault. For A2 that is 124,018 refusing recoveries of 1,022,767
states, for P2 32,092 of 10,000,428 and for B2 66,364 of 23,737,055.

### 4.4 Targeted paired traces

`traces67.py` drives a single history to each cell of the
[paired table](#21-paired-histories). **Predictions were written first**
(`pred67.md`) and the program was run afterwards. Cases H1 to H4 were
driven. H5 to H7 were checked as categories of the exhaustive runs, and
not as individual traces. P2 was run exhaustively and not in the traces.

| Case | Control | A1 | A2 | A2s | B1 | B2 |
| --- | --- | --- | --- | --- | --- | --- |
| H1a, cut | end, ok | end, ok | end, ok | end, ok | end, ok | end, ok |
| H1b, acknowledged and lost | **end, violates** | refuse | refuse | refuse | install | install |
| H1c, reply lost | install | install | install | install | install | install |
| H2b, image lost | **discard, violates** | refuse | refuse | refuse | install | install |
| H3, middle lost | **end, violates** | refuse | refuse | refuse | install | install |
| H1a with witness persisted by the payload flush | | | | **refuse, violates** | | |
| H4 T3, newest tail slot reverted (slot A / slot B) | **install, violates** / refuse, tail pair | **install, violates** / refuse, tail pair | end / refuse, tail pair | end / refuse, tail pair | **install, violates** / refuse, tail pair | end for each of the four slots |
| H4 T3b, acknowledged `t`, cut | install | install | install | install | install | install |

- The control's H1a and H1b media are identical, block for block, when the
  cut leaves the new data block.
- The control's and B1's T3 media equal T3b's (checked block for block), so
  no rule over those bytes can pass both. A1's differ in the witness
  blocks, which is the evidence it adds.
- Violations in the run: eight. Control five (H1b, H2b, H3, H3b, H4), A1
  one (H4), B1 one (H4), A2s one (H1a with the witness persisted).

**Prediction misses.** The B2 T3 prediction was wrong. I predicted a
resurrection, because the mirror does not carry the epoch. The mirror holds
the *newest* tail, which is enough. Four predicates were also wrong in the
program, not in the design: H1a for A2s needed a witness-present variant;
H1c needed the first data block present; H3's report read the wrong
outcome; and the byte-identity check needed the data block present on
both sides, which is what an ordinary cut before the acknowledgement may
leave. Each was fixed and rerun. Nothing was fitted to the result.

### 4.5 Rejected designs

Each rejected design with its shortest counterexample. Traces are from the
`F1`, `BFS`, and `BFS2` runs. `BFS` is breadth first, so these are shortest
at the bound; the `F1` runs keep the shortest per fault class.

- **Control.** Acknowledged transaction 2, idle, OS crash, garbage on the
  descriptor `r0`: recovery stops at 1, acknowledged 2. One commit, one
  crash, one fault. Breadth-first at `cmax = 2`, `kmax = 1`: 360 losses.
- **A1** (witness without epoch). Commit 2 and cut with its descriptor
  persisted and an image missing; recovery discards 2 and advances to epoch
  1. Commit 2 again to the same position and cut with its images persisted
  and its descriptor not, which leaves the retired descriptor at the
  position. The newest tail slot becomes garbage or loses its write.
  Recovery reads the older tail, epoch 0, finds descriptor 2 whose images
  now match, and **accepts the retired descriptor**. The witness holds a sequence and no epoch, so it
  cannot say 2 was retired. Breadth first at `cmax = 2`, `kmax = 2`: 10
  recoveries.
- **A2s** (witness in the payload flush). Commit 2, cut after the flush with
  the witness persisted and the descriptor not: `refuse: accepted
  transaction missing 2`, **with no fault**. 3,906 false refusals in
  49,285 states; 105 at the breadth-first bound. An ordinary cut becomes
  a refusal.
- **B1** (ring mirrored, tails not). Commits 2, 3 and 4, a checkpoint through
  4 with only its floor flush done, a cut, and a lost write on the newest
  tail slot: **loss of acknowledged 4, mixed homes** (homes at 2, tail at 1).
  Shortest overall, breadth first at `cmax = 2`, `kmax = 2`: the A1
  sequence above, which accepts retired 2 (558 recoveries).

### 4.6 Failures in at least two intervals

One history with a fault in each of two intervals. Runs `F2` (one fault per
interval, an interval ends at every crash) and `G2` (a second fault only
after a completed repair):

| Run | Design | States | Loss of ack. | Retired | Mixed homes | Gap evidence | Window loss |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| F2 | control | 3,875,064 | 153,352 | 984 | 11,024 | 19,532 | 37,198 |
| F2 | A2 | 8,110,751 | **3,604** | - | **864** | 488 | 450 |
| F2 | P2 | not finished: killed for memory | | | | | |
| G2 | control | 2,227,800 | 65,444 | 984 | 152 | 9,024 | 9,778 |
| G2 | **A2** | 4,063,292 | - | - | - | - | - |
| G2 | B2 | not run: stopped to protect the P2 runs | | | | | |
| G2 | **P2** | 68,084,237 | - | - | - | - | 119,962 |

**The A2 failure under F2** is the inherent limit of section 1.1. The
shortest: A2 commits 2 and checkpoints; the cut leaves witness `W0`
lost (interval 1). Recovery installs and crashes at flush 2, after the
fence and before the witness bump is durable. The next interval, a lost
write on the image of 2: the witness is gone and the ring has one bad image,
so recovery stops at 1 with 2 acknowledged. The same happens for two
tail faults with a crash between them (`lost:tail | lost:tail`, mixed
homes). **Each fault hit the only surviving copy before the repair of the
first returned.** G2 removes exactly those histories and shows zero.

The G2 runs hold across `fint = 1`. A history with two faults in one
interval was not run and is outside the contract.

### 4.7 What was executed and what was reasoned

| Item | Status |
| --- | --- |
| F1, no-fault, F2, G2 on the listed designs | Executed, bounded as above |
| H1 to H4 traces, control, A1, A2, A2s, B1, B2 | Executed, predictions first |
| H1 to H4 traces for P2 | **Reasoned only** |
| H5 to H7 | Predicted first, checked as categories of the exhaustive runs; no individual trace |
| A design with one extra block of parity covering `D` too | Not evaluated |
| Witness shared with the next transaction's payload flush | Not evaluated |
| P2 under F2 | Started, killed for memory, no result |
| B2 under F2 and G2 | Not run |
| More than 3 commits or 2 crashes, more than one file, groups | Not run |

### 4.8 Bounds, assumptions, exclusions and reproduction

- **Exact bounds.** `R = 6` (`R = 10` for P2), three data blocks, one file,
  `cmax = 3`, `kmax = 2`. A ring of six holds two transactions of three
  positions. It does not exercise a wrap with variable-length
  transactions, a transaction of 250 images, or `J = 512`.
- **Assumptions.** Single group. Honest flushes except where stated. A
  fault is whole-block. Ring, mirror and data blocks are not torn.
- **Exclusions.** Hybrid images. Homes. Other groups. The Q8 retention
  budget (the model retains every image). `fint > 1`. Faults while running.
- **Tools.** Python 3.13.18, standard library only. No random seed:
  the search is exhaustive and deterministic, and Python's hash
  randomization changes only which equal-length trace is kept.
- **Inputs.** `q67.py`, `drive67.py`, `traces67.py`, `pricing.py`, `pred67.md`.
  Hashes (sha256):

```text
q67.py   a89627fd9a7824afe45b6d00617a7be5fd68f36a89cc8b941df74ccf3457b68d
drive67.py 4e52ee61cfc33e322fad4f06abdfac5435c0cd070d9c0a567bf6a62ba3d1d517
traces67.py 74369d5cd53aa31b4e1b03f5f27ae55089cad11423638dba751ca77575033b5f
pricing.py 381ea0e6165fd37b75c33faf415e3446e9b03562aea4e4894af96f16581555b0
pred67.md 48c5e57e5bfc8cfc5fbdeb40f7194da696d2a2a07b633f5942fedd0748913a2a
```
`q67.py` gained the `--gated` option after the F1 and F2 runs of the
control, A1, A2, A2s, B1, B2 and P2. The default path is unchanged. The
`F1` and `BFS` runs used the earlier file. The scratch programs are not in
the repository, and these hashes identify them for a reviewer who is given
the files.

- **Commands.**

```text
python3 q67.py C0 --cmax 3 --kmax 2 --fmax 1 --label F1 --traces
python3 q67.py P2 --R 10 --cmax 3 --kmax 2 --fmax 1 --label F1 --traces
python3 q67.py A2 --cmax 3 --kmax 2 --fmax 2 --fint 1 --label F2 --traces
python3 q67.py A2 --cmax 3 --kmax 2 --fmax 2 --fint 1 --gated --label G2 --traces
python3 q67.py A1 --cmax 2 --kmax 2 --fmax 1 --label BFS2 --bfs --traces
python3 traces67.py
python3 pricing.py
```

The model is a model of the rules. It checks no code, because none exists,
and makes no claim about physical power loss or performance.

## 5. Pricing

Every figure below is derived from the guardrail rows. The deltas are
estimates until an implementation measures them, and none is a performance
claim. All counts are 4 KiB blocks. Flushes are listed as *two-flush
order / `DATA_CHECK`*. A *serial durability step* is one flush the caller
waits for in sequence; in these designs each flush is one step.

### 5.1 Per operation, against the control

| Operation (sync time) | Control | A2 | B2 | P2 |
| --- | --- | --- | --- | --- |
| 4 KiB COW overwrite, `fsync` | 2/1, 20 KiB | 3/2, 24 KiB (+4) | 2/1, 36 KiB (+16) | 2/1, 28 KiB (+8) |
| 4 KiB COW overwrite, `fdatasync` | 2/1, 16 KiB | 3/2, 20 KiB (+4) | 2/1, 28 KiB (+12) | 2/1, 24 KiB (+8) |
| 128 KiB overwrite, sync | 2/1, 144 KiB | 3/2, 148 KiB (+4) | 2/1, 160 KiB (+16) | 2/1, 152 KiB (+8) |
| Rename, metadata only | 1/1, 16 KiB | 2/2, 20 KiB (+4) | 1/1, 32 KiB (+16) | 1/1, 24 KiB (+8) |

**Against the deterministic limits.** The limits are 2/1 flushes and
20, 16, 144 and 16 KiB.

- **A2 misses**: the flush limit of every row, the byte limit of every
  row, and removes the one-flush advantage of `DATA_CHECK`, which then
  equals the control's two-flush order.
- **P2 misses** the byte limit of every row (28, 24, 152 and 24 KiB), by 8
  KiB; it meets every flush limit.
- **B2 misses** the byte limit of every row, by 16, 12, 16 and 16 KiB; it
  meets every flush limit.
- `pricing.py` checks each row against its limit by arithmetic. It counts
  the control's blocks as the table's *Basis* column lists them, and adds
  each candidate's blocks in the category where that candidate writes
  them: witness, copies and parity belong to the commit, mirror tail
  writes to the checkpoint or recovery. No block moved between categories.

**Timed limits.** The flush-share estimate, using the registered
formulas, with the flush count only. It ignores the bytes added.

| Workload | Control estimate | A2 | P2, B2 |
| --- | --- | --- | --- |
| 4 KiB overwrite, two flushes | about 1.99× v3 | 3 flushes: about 1.50× | about 1.99× |
| 4 KiB overwrite, `DATA_CHECK` | about 2.97× | 2 flushes: about 1.99× | about 2.97× |
| Rename | about 2.24× | 2 flushes: about 1.71× | about 2.24× |

These are the registered formulas `1 / (0.171 + 0.829 * f / 5)` and
`1 / (0.308 + 0.692 * f / 5)`, with `f` the flush count. They are
estimates, ignore the added bytes, and every row stays above the
1.0× floor. The bytes' effect is not estimated.

### 5.2 Amortized, and by phase

| Phase | Control | A2 | B2 | P2 |
| --- | --- | --- | --- | --- |
| Acknowledgement | as 5.1 | +1 flush, +4 KiB per commit | +1 copy of every log block | +2 blocks per commit |
| Grouped commits | one commit per group, split over its operations | The witness is per commit, so per operation it falls with the group | the copies fall the same way | the same |
| Checkpoint (installing) | 3 flushes, 2 tail writes, homes | same | same flushes, +2 mirror tail writes (+8 KiB) | same as B2 |
| `syncfs` and unmount | one more flush and one more 4 KiB write than before F1 | same | +1 mirror write per publication | same |
| Recovery, installing | 4 flushes (fence, floor, homes, final tail) | **5** (+witness bump) | 4, +2 mirror writes | 4, +2 mirror writes |
| Recovery, nothing to install | 2 flushes | **3** | 2, +1 mirror write | 2, +1 mirror write |

For a pipeline of back-to-back commits, writing the witness of `t` in the
same flush as `t + 1`'s payload would hide most of A2's flush. That was not
modelled or priced, and it needs its own evaluation, because the witness of
`t` would then wait for a flush it does not control.

### 5.3 Capacity, reads and memory

`J * N <= 65,536` holds for every candidate, because `J` keeps its meaning
as the total number of blocks of the journal region. Each candidate
subtracts its own blocks from the ring. Memory is the
[combined bound](format1.md#recovery-bounds) `4112 I + 64 T + 24 R + 24,576`
recomputed for each ring, with `K` the smallest number of transactions.

| `J` | Design | Ring `R` | Two maximal fit | Most images `I` | Working memory at most | Tail and evidence reads | Ring reads at most |
| ---: | --- | ---: | --- | ---: | ---: | ---: | ---: |
| 512 | control | 510 | yes | 507 | 2.02 MiB | 2 | 510 |
| 512 | A2 | 508 | yes | 505 | 2.02 MiB | 4 | 508 |
| 512 | B2 | 254 per copy | **no** | 252 | 1.03 MiB | 4 | 508 |
| 512 | P2 | 508 | yes | 500 | 2.01 MiB | 4 | 508 |
| 1,024 | control | 1,022 | yes | 1,017 | 4.04 MiB | 2 | 1,022 |
| 1,024 | A2 | 1,020 | yes | 1,015 | 4.04 MiB | 4 | 1,020 |
| 1,024 | B2 | 510 per copy | yes | 507 | 2.04 MiB | 4 | 1,020 |
| 1,024 | P2 | 1,020 | yes | 1,005 | 4.00 MiB | 4 | 1,020 |
| 65,536 | control | 65,534 | yes | 65,272 | 257.50 MiB | 2 | 65,534 |
| 65,536 | A2 | 65,532 | yes | 65,270 | 257.50 MiB | 4 | 65,532 |
| 65,536 | B2 | 32,766 per copy | yes | 32,635 | 128.77 MiB | 4 | 65,532 |
| 65,536 | P2 | 65,532 | yes | 64,752 | 255.48 MiB | 4 | 65,532 |

- **Headers, tails, witnesses, end probes.** The "tail and evidence reads"
  column counts two tail slots and two witness blocks (A2), or two tails and
  two mirror tails (B2, P2). It is a count of blocks, and the byte figure is
  4 KiB each. The end probe at the tail of the ring is a read in the ring
  total.
- **Redundant reads.** B2 reads at most both copies, so the ring-read
  maximum equals twice `R_copy`, which is `J - 4`, no more than the
  control's `J - 2`. P2 reads `D'` and `PAR` inside the same positions.
  The page counts behind the memory column are estimates, labelled so. Summary home I/O is separate and
  unchanged.
- **Repair traffic.** In a writable recovery, repair writes are the
  witness bump (A2), or the mirror writes (B2, P2): one 4 KiB write per
  publication.
- **Newly reserved space.** A2: two blocks per group. B2: two mirror tail
  blocks and the whole second ring. P2: two mirror tail blocks, and `D'`
  and `PAR` inside the ring.
- **Ceilings.** Every candidate's ring read is at most `J - 4`, below the
  control's `J - 2`, so with `J * N <= 65,536` the combined journal and
  `DATA_CHECK` read ceiling of 512 MiB holds with no delta. The 256 MiB pin
  ceiling applies to image pages. Their most at `J = 65,536` are 254.97 MiB
  (control), 254.96 (A2), 127.48 (B2) and 252.94 (P2). The memory column
  adds the diagnostic allowance, which is why the control's total stays at
  the 257.50 MiB the [combined bound](format1.md#recovery-bounds) already
  gives. No candidate misses either ceiling.
- **Diagnostic state.** A2 adds two 64-byte records. B2 and P2 add none. The
  [48-byte records](format1.md#recovery-bounds) per external data block and
  the `24 R` damage reports are unchanged. P2's rebuild needs one more
  image page, 4 KiB.

## Recommendation

### Ranking

Criteria, in order: the model result, then cost against the guardrails,
then implementation surface.

1. **A2** on evidence. Zero violations in 1,022,767 states under F1 and
   4,063,292 under G2, no false refusal, the smallest layout change (two
   blocks and a witness rule), no change to descriptors, images, ring order
   or tails, and it adds no position that file content can occupy. It
   costs one flush per commit and misses every deterministic flush row.
2. **P2** on cost. It keeps every flush row and the one-flush
   `DATA_CHECK` order, at +8 KiB per commit. It shows no loss and no
   mixed homes under F1. It changes the ring layout, the position
   arithmetic, the floor range and the capacity of a transaction
   (253 positions), and has no targeted traces. Its G2 run shows no loss, retired return or
   mixed homes in 68,084,237 states ([section 4.6](#46-failures-in-at-least-two-intervals)).
   Its F2 run did not finish.
3. **B2.** It has the largest byte cost, halves the ring and fails the
   two-maximal-transaction rule at `J = 512`. It is the simplest to reason
   about.

Rejected: A1, A2s, B1 ([rejected designs](#45-rejected-designs)).

**Smallest conflicting requirements.** No tested design meets all of: an
acknowledged commit at the control's flush count, at the control's bytes,
and survival of one lost ring block. A design with one fewer flush needs
redundancy, which costs at least two blocks in the tested layouts. A design
with fewer bytes needs an ordering barrier, which costs one flush. This is
a tested result, not a proof of a lower bound. The tradeoff is
**flushes against bytes**, and PERF2 puts the cost of a flush far above
the cost of a few kilobytes on that guest. That is an estimate from one
guest, and this paper does not rely on it.

### Proposed fallback table

For the owner's approval. It applies to A2, with B2 and P2 in the last
column where they differ.

| Condition at restart | Outcome | Writes |
| --- | --- | --- |
| Two valid slots, adjacent pair | Select the newer | per recovery |
| One valid slot, witness epoch not above its epoch | Select it; witness and ring decide | per recovery |
| One valid slot, witness epoch exactly one above | Select it; accept only `<= w`; history beyond is retired | per recovery |
| Witness epoch more than one above | Refuse, "witness epoch jump" | none |
| Both slots unusable | Refuse, "no valid tail" | none |
| Contradictory pair or copies | Refuse, "tail pair" or "tail copies differ" | none |
| Mandatory transaction missing or its image failing | Refuse, "accepted transaction missing" or "image failure" | none |
| Valid descriptor beyond a gap | Refuse. No replay across the gap | none |
| Later-epoch descriptor at a reused position | Refuse, "future epoch" | none |
| Reverted stale slot, latest intact | A2: refuse "tail pair". B2, P2: select the latest | none (A2) |

### Remaining counterexamples

- Two faults in two intervals with no completed repair between them: loss
  of acknowledged history for every tested design (A2, F2).
- A refused group stays unprotected, and faults accumulate across restarts.
- The newest acknowledged `DATA_CHECK` transaction after damage to external
  data stays the documented window for the control, B2 and P2.
- Hybrid: nothing here makes hybrid safe.
- Not run: B2 under F2 and G2, P2 under F2, more than three commits, grouped transactions,
  wrap with variable-length transactions, `J = 512`.

### Owner decisions

1. **Mechanism for Q6.** A2, P2, B2, or none yet. This paper recommends
   neither as approved.
2. **Guardrail amendment.** A2 needs the flush rows relaxed (3/2, 2/2
   for rename) and the byte rows raised by 4 KiB. P2 needs the byte rows
   raised by 8 KiB. B2 needs 12 to 16 KiB. This paper edits no threshold.
3. **Independence rule.** Accept "faults separated by a completed repair"
   as the guarantee, and the outside-guarantee window of section 1.1.
4. **Q7 policy.** Accept or amend the fallback table above.
5. **`DATA_CHECK` window.** Keep the documented window, or accept that A2
   closes it for acknowledged transactions.
6. **Capacity.** A2 and P2: `J` counts the new blocks, `R = J - 4`. B2:
   raise the minimum `J` to 1,008 or cut the largest transaction.
7. **Evidence still wanted before approval.** Targeted P2 traces, B2 under
   G2, P2 and B2 under F2, and larger bounds.
8. **Hybrid.** Stays disabled; its requirements are unchanged.

### Layout fields affected

All of them provisional until the freeze. None is encoded anywhere.

| Field | A2 | B2 | P2 |
| --- | --- | --- | --- |
| Journal region size and `R` | `R = J - 4` | `R = (J - 4) / 2` per copy | `R = J - 4` |
| Tail slots | unchanged | two mirror slots `TM`, `TM2` | the same |
| Witness blocks `W0`, `W1`, record, epoch rule | new | none | none |
| Descriptor position arithmetic | unchanged | mirror offset | `n + 3` positions, `D'` at `pos + 1` |
| Parity block and descriptor entry checksum use | none | none | new |
| Install floor range `c < a <= c + floor(R / L)` | `L = 2` | `L = 2` | `L = 4` |
| Header probe | counts witness blocks | counts mirrors | counts mirrors |
| Codec vectors | witness vectors | mirror vectors | parity and mirror vectors |

No decision is recorded here. META1, META2a and the freeze stay open.
