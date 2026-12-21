# AFS-FORMAT1 · Q6 feasibility across interrupted recoveries

**Design analysis, 2026-12-21. Nothing here is approved.** This note supports
an owner decision. It follows the [Q6 and Q7 decision paper](q6-q7-decision.md)
(merged in PR #41) and changes none of its results. Q6, Q7, hybrid
eligibility, META1, META2a and the format freeze stay open. The accepted
policy, the Q8 retention decision, the recovery fence and every guardrail are
unchanged. No codec, code, dependency or CI change is proposed. All programs
ran in a scratch directory outside the checkout.

## Short answer

**Question.** Can a design based entirely on ordinary journal blocks meet the
accepted policy across arbitrarily many interrupted recoveries?

**No, under the literal reading, and the reason is narrow.** Take a
metadata-only transaction whose acknowledged state differs from the state
before the commit only in journal blocks (ring blocks, tail slots and
whatever copies or witnesses a design adds). One added fault per restart
interval can revert one such block to its previous durable content per
interval. If each recovery is cut before it changes anything, after as many
intervals as there are differing blocks the durable bytes equal the bytes of
an ordinary cut that persisted nothing. Recovery reads only bytes, so it
cannot answer the two histories differently. The ordinary cut requires a
usable state and the acknowledged history requires an install or a refusal.
Adding copies postpones this by one interval per copy and never removes it
([section 4](#4-the-limited-argument)).

**The result rests on four premises, each of which an owner decision or a
storage guarantee could change:**

1. **Intervals are not gated.** Faults count per interval, and an interval
   that ends in an interrupted recovery restores nothing. A cap on
   *outstanding* damage, cleared by a completed recovery (the G2 reading of
   PR #41), removes this premise.
2. **A refusal writes nothing and therefore protects nothing.** The accepted
   rule gives a refusing group zero writes and flushes. The next open sees the
   same bytes plus the next fault.
3. **A lost write returns the block to a value that an ordinary cut could also
   have left.** That holds for a block first written by the commit. For a block
   written several times, what the device remembers is an unstated guarantee
   ([section 3.4](#34-identical-rewrites)).
4. **Every block that distinguishes the acknowledged state lies in the fault
   scope** (ring blocks and tail slots). Homes are excluded from Q6 by
   decision, not by a guarantee. Evidence in a block that is *not* revertible
   would break the argument. That is an external assumption, not something the
   filesystem can verify.

**Recommendation** ([section 5](#5-options-and-recommendation)): do not add a
copy, a flush or a weaker guarantee yet. Ask the owner first to state which
histories the policy admits, and to restate Q6 as a cap on *outstanding*
(unrepaired) damage with an explicit repair boundary, which is a statement
about the guarantee and not a mechanism. Mechanism choice (A2, P2 or B2 of the
earlier paper) follows from the cap and stays open.

## 1. The state visible on reopen

### 1.1 What recovery can use

A reopen reads **visible bytes**: every block a read returns (the volume
header, both tail slots and any copies, the ring, the witness blocks of a
candidate, the homes and the data blocks). After a kernel crash the cache
survives, so visible bytes may exceed durable bytes until a flush, and a later
power loss may drop any subset. That is why recovery's first act is the fence
flush. Recovery is a function of the visible bytes and of the instant at which
it is cut. **Nothing else counts as evidence:**

- the caller's knowledge that a commit returned (a lost reply is ordinary);
- a label in a model or a test history ("acknowledged");
- a volatile record of a previous open, for example "this group refused last
  time". It does not survive a crash, and the refusal wrote nothing.

### 1.2 Operations that could distinguish two observations

Recovery can read blocks, compare them, flush (the fence), write the floor
record, homes and final tail, and refuse. Reads and comparisons are functions
of the bytes. A flush and a write change durable state only if they complete.
**No operation takes any input except the visible bytes and the interrupt
schedule.** If two histories leave the same visible bytes, no recovery
operation separates them.

### 1.3 Histories the policy admits

The text of the [policy](format1.md#journal-damage-after-acknowledgement) says
"at most one fault between two restarts", and that the fault replaces one ring
block or tail slot "with garbage or with its previous durable content". It
leaves four points open. Each reading changes the answer.

| Point | Reading | Admitted histories | Decision needed |
| --- | --- | --- | --- |
| Faults per history | **F-finite**: at most `f` faults in the whole history | f faults, any restarts | Whether the guarantee is for `f = 1` only. The model checked `f = 1` (F1) |
| | **F-interval**: at most one fault per restart interval, unlimited intervals | unbounded faults, one per interval | Literal reading |
| What ends an interval | **Any open**, including an open that refused and an open cut before its fence completes | repeated reopen of a refused group, one fault each | Whether a refusal ends the history |
| | **Completed recovery only** | at most one fault until a recovery completes (G2) | Whether "restart" means a completed one |
| Outstanding damage | **Cap `m`** | at most `m` unrepaired faults at once, any number over time | The value of `m`, and what "repaired" means |
| Previous durable content | **A**: the block's immediate predecessor | a block written `n` times needs `n` reversions to reach blank | The storage guarantee ([section 3.4](#34-identical-rewrites)) |
| | **B**: any earlier durable content, including the blank before the first write | one reversion reaches blank however often the block was written | |

Ordinary crashes stay usable under all readings: partial persistence of an
interrupted flush (any subset, a 4 KiB tail or witness block may tear), a lost
reply, and a kernel crash followed by power loss. A damaged group may refuse
before any write or flush. **A refusal that leaves the bytes unchanged is not a
repair.** The group is in the same state at the next open, with whatever
fault arrives in between. The external `DATA_CHECK` window is separate and
unchanged. All examples below are metadata-only, with no external data.

### 1.4 The starting state

Examples 1 to 5 share this state. A volume group with an empty live ring. The
target ring positions are blank (previously unwritten). The tail is
`T(k = 1, c = 1, epoch e = 0)`, with no floor and no successor. Homes are
unchanged and no checkpoint has run. One transaction, `t = 2`, has one
descriptor `D` and one indispensable metadata image `I`. In a layout with `k`
copies, `D` and `I` are each written to `k` separate blocks `D0..Dk-1` and
`I0..Ik-1` **in the same payload flush**. No data blocks, no external-data
fault, no later transaction.

## 2. Executed examples

Each example lists the start state, the ordered steps, the prediction written
before the run, the observed result and the engine that produced it. The
engine is [section 6.1](#61-the-trace-engine-pseudocode). `.` is a blank
block, `d` and `i` are valid copies. A cut at the fence means a power cut
after the recovery's classification and before its fence flush completes, so
no write persists.

### 2.1 Example 0: the control from PR #41

`pair67.py` of the earlier paper was rerun unchanged (hash in
[section 6.3](#63-executed-reasoned-assumed)). Its B2 row is the two-copy
case. Output:

```text
A2: durable observations identical: True; action on X: discard; action on Y: discard
B2: durable observations identical: True; action on X: discard; action on Y: discard
P2 two images: durable observations identical: True; action on X: discard; action on Y: discard
```

### 2.2 Example 1: two copies, two intervals (the independent reproduction)

Layout `D x2, I x2`.

| Step | Event | `D0 D1 I0 I1` | What recovery would do if it ran |
| --- | --- | --- | --- |
| 0 | Acknowledged | `d d i i` | install |
| 1 | Interval 1: `I1` reverts to blank. Recovery is cut at the fence | `d d i .` | install |
| 2 | Interval 2: `I0` reverts to blank. Recovery is cut at the fence | `d d . .` | **discard** |
| X | Ordinary cut that persisted both `D` copies and no `I` copy | `d d . .` | |

**Prediction** (written first): bytes at step 2 equal X, and discard follows.
**Observed:** identical bytes, decision `discard`, feasible actions
`{discard, end, refuse}`. X allows `{install, discard, end}` and Y allows
`{install, refuse}`, and `install` is infeasible, so **the intersection is
empty**. This agrees with the PR #41 B2 row.

### 2.3 Example 2: three copies, three intervals

Layout `D x3, I x3`. One added fault per interval, recovery cut at the fence
each time.

| Step | Event | `D0 D1 D2 I0 I1 I2` | Recovery if it ran |
| --- | --- | --- | --- |
| 0 | Acknowledged | `d d d i i i` | install |
| 1 | Interval 1: `I2` reverts. Cut at the fence | `d d d i i .` | install |
| 2 | Interval 2: `I1` reverts. Cut at the fence | `d d d i . .` | install |
| 3 | Interval 3: `I0` reverts. Recovery runs | `d d d . . .` | **discard** |
| X | Ordinary cut persisting the `D` copies and no `I` copy | `d d d . . .` | |

**Predicted and observed:** steps 1 and 2 are not conflicted (every item has a
copy, so install is feasible and allowed for both histories). Step 3 equals X
byte for byte, the decision is `discard`, and the intersection of allowed
actions is empty. **Three copies need three intervals. They do not remove the
conflict.**

### 2.4 Example 3: what a refusal does at the next open

Rule R*: refuse while between one and `k - 1` copies of `I` are valid.

| Observation | Result |
| --- | --- |
| X: ordinary cut persisting `D x3` and `I0, I1` (`d d d i i .`) | **refuse. A false refusal on an ordinary cut** |
| Y after step 1 and step 2 of Example 2 | refuse, no write |
| Y after step 3 | `d d d . . .`: the rule now says **discard**, and the loss is silent |

The refusals at steps 1 and 2 changed no byte. **At the next open the group is
in the same state and the next fault arrives.** If the policy treats a refusal
as ending the history, Example 2 needs an operator to stop reopening it. That
is an external assumption. The filesystem cannot verify it, since a volatile
"refused last time" record does not survive.

### 2.5 Example 4: Q7, a retired transaction and fallback after reuse

Start state: the older tail `Told = T(k = 2, c = 1, e = 0)`. Transaction
`t = 2` at epoch 0 has a valid descriptor and images at its ring position.
The group was recovered after an ordinary cut that left `t` incomplete, so it
was discarded and the final recovery tail `N = T(k = 3, c = 1, e = 1)`
published, in `k` copies written in one flush. `t` stays retired because the
newer tail records epoch 1. The older tail and the retired `t` remain durable.
This is the "T3" state of the earlier paper.

| Copies of `N` | Reverted | Bytes equal the T3b bytes? | Recovery |
| --- | --- | --- | --- |
| 3 | 0 | no | newest tail usable: `t` stays retired |
| 3 | 1 | no | same |
| 3 | 2 | no | same |
| 3 | 3 (one per interval, recoveries cut at the fence) | **yes** | older tail `e = 0` with a valid `t` |

**T3b** is an acknowledged `t`, a power cut, and no later publication. It
leaves exactly the older tail and a valid `t`. The ordinary history requires
`t` to be installed. T3 requires that the retired `t` is not installed.
**Intersection: empty after the last reversion.** The **fallback to the older
tail** is the unsafe step. **Tail copies move the conflict by one interval each
and settle nothing about Q7**: a sole or older tail still proves nothing about
whether a newer one existed ([tail fallback](format1.md#tail-fallback)).

### 2.6 Example 5: a recovery that completes

The same three-copy history, except that in interval 3 recovery is **not cut**.

| Step | Event | Bytes | Result |
| --- | --- | --- | --- |
| 2 | after two reversions | `d d d i . .` | install is feasible |
| 3 | recovery runs to completion: homes hold `I`, final tail epoch 1 flushed | homes changed | installed state |
| 4 | the next fault reverts `I0` | `d d d . . .` plus changed homes and tail | keep the installed state |

**Observed:** the bytes **differ from X** (the homes and the final tail), so
the conflict does not arise. This is the premise the argument needs and G2
removes: **a completed recovery moves the protection out of the revertible
blocks.** The engine abstracts the home update as one block `H = I`. It does
not model the floor record, the home checksums or the final tail's fields.

## 3. What a lost write can revert

### 3.1 Destroy against revert

A **destroyed** block (garbage) fails its checks. An invalid block can still
be evidence: a descriptor position holding garbage, beside valid later
history, supports a refusal. A **reverted** block holds an older value that
may pass every check. Reverting the only copy of the newest tail to the older
tail is **invisible** without evidence elsewhere. The earlier paper's gaps
(T3, H5, H7b) are all reversions. Garbage faults can sometimes be answered
with a refusal that is justified from the bytes. Reversions to a valid value
cannot.

### 3.2 Previous durable content

For a block `b`, define its durable sequence `v0, v1, ..., vn`: `v0` is the
content before the first write (blank for a ring position never used), and
each `vi` is the content after the `i`-th write whose flush returned. A lost
write after flush `n` sets `b` to a value from that sequence. Under
**reading A** it is `v(n-1)`, and the reverted value is then the block's
current content with its own predecessor. Under **reading B** it may be any
`vj`, `j < n`.

### 3.3 What the commit's own blocks revert to

Every block written for the first time by the commit has `v0` = pre-commit
content, and an ordinary cut leaves exactly the pre-commit content for a block
that did not persist. A single reversion of such a block therefore yields a
value an ordinary cut could also have left. This is premise 3 of the
argument and it holds without any assumption for the commit's own blocks.

### 3.4 Identical rewrites

Writing a block again with the **same** bytes is a new write. Whether it adds
protection depends on the reading:

| Reading | One block written 3 times with identical bytes | Reversions to blank |
| --- | --- | --- |
| A | each reversion removes one write | 3 (observed by the engine) |
| B | one reversion reaches the pre-write content | 1 (observed) |

**No independent failure domain follows from a repeated write.** Under
reading A each rewrite costs one serial flush and buys one extra interval,
the same as one more copy in a separate block, and no more. Under reading B it
buys nothing. The choice between A and B is a storage guarantee the policy
does not state. The filesystem cannot verify it. Copies in separate blocks
are the only construction that does not depend on it, and even then the
guarantee needed is that reversions of different blocks are independent.

## 4. The limited argument

### 4.1 Premises

Suppose a successful acknowledged commit differs from an ordinary
pre-acknowledgement cut in finitely many protected blocks. Let `S_a` be the
durable state after the acknowledged commit and `S_x` the state after an
ordinary cut that persisted none of the commit's journal writes.

- **P1 (finite, in scope).** `S_a` and `S_x` differ in a finite set `B` of
  blocks, each a ring block or tail slot, or a copy, witness or mirror a
  design adds to the journal region.
- **P2 (the cut value is a revert target).** For each `b` in `B` the value in
  `S_x` is a value the lost write can produce (section 3.3 for first writes).
- **P3 (independent intervals).** The reversions fall in separate legal
  intervals, one per interval, unlimited in number, and no interval is
  required to restore anything.
- **P4 (recovery reads bytes).** Recovery is a function of the visible bytes
  and the cut point (section 1.2).
- **P5 (interruptible).** Each recovery can be cut before any durable change.
  A power cut can precede any write persisting, and the persisted subset may
  be empty. The mandatory fence only makes the first durable change later.
- **P6 (the ordinary cut must be usable).** The bytes of `S_x` arise from an
  ordinary cut with adequate resources, so recovery must not refuse them.

### 4.2 The argument

After `|B|` intervals, each reverting one block of `B`, with every recovery
cut before it changes anything, the durable bytes equal those of `S_x`
(P1, P2, P3, P5). By P4 recovery returns the same action on both. By P6 that
action is not a refusal. The acknowledged history requires an install or a
refusal, so it must be an install. An install needs the commit's evidence, and
`S_x` holds none of it, so the action is a discard or an end. The acknowledged
transaction is lost silently. **Therefore, under P1 to P6, no recovery rule is
correct for all admitted histories, whatever finite number of copies or
ordering barriers the design uses.**

### 4.3 Which step is invalid for which design

- **A completed recovery between faults (G2, or a cap `m`).** P3 fails in the
  form needed. After a completed recovery the evidence lives in the homes and
  the final tail, which differ from `S_x`. Example 5 shows it. P5 is not
  violated, since the adversary may still cut every recovery, but then
  outstanding damage stays at `m` and a cap bounds the faults to fewer than the
  copies.
- **A durable refusal mark.** P4 holds only if the mark is a byte. A mark
  written by the refusal is a write, which the zero-write refusal rule
  forbids, and the mark is itself a block that can revert, so it is another
  copy, not an escape.
- **Evidence outside the fault scope.** P1 fails if one distinguishing block is
  not revertible. That is an assumption about a block class (for example a
  commit counter in a region the policy exempts), not something recovery can
  check. Anything a reversion can reach is in `B`.
- **Reading A with repeated identical writes.** P2 still holds and `|B|` grows
  with each rewrite. The argument survives with more intervals.
- **Ordering barriers (A2).** The witness is in `B`. Reverting the payload and
  the witness takes two intervals. The argument survives with more intervals.

**Scope.** This is a statement about designs whose evidence of an acknowledged
commit is held entirely in blocks that a lost write can revert to their
pre-commit values, under P1 to P6. It is not a theorem about storage
protocols in general. A device that offers an atomic non-revertible counter, a
write that survives later reversion, or a bounded count of reversions per
region would change P1 or P2.

### 4.4 Premises tested

Example 2 (P3 and P5 hold: conflict at the third reversion), Example 3 (P4
and P6: a refusal rule makes it worse), Example 5 (P5 is exercised by
completing the recovery, and the conflict disappears), Example 4 (the same
for tails) and Section 3.4 (P2 with repeated writes). **The cap check:** with
`m + 1` copies and at most `m` faults since the last completed recovery,
every history installs (the engine, `m = 1` with 2 copies and `m = 2` with 3
copies). With `m + 1` faults the history discards.

## 5. Options and recommendation

For each option, "verified" is what the filesystem can check from bytes.
"Assumed" is what it cannot.

| Option | Verified | Assumed externally | When the assumption fails |
| --- | --- | --- | --- |
| **Keep the current policy** (F-interval, any open) | nothing beyond the earlier checks | none | The argument of section 4 applies. No design over ordinary journal blocks meets it, so the policy cannot be certified |
| **Cap `m` on outstanding damage** (G2 is `m = 1` cleared by a completed recovery) | each completed recovery restores evidence, and a refusal preserves bytes | at most `m` revertible faults between completed recoveries, including during a refusal and across cut recoveries | a cap breach is silent loss, as in Example 2. A refusal does not stop accumulation |
| **Independent evidence in a fault-exempt block** | the block's own checks | the block class is never reverted | the block reverts and the rest cannot detect it. The class must be named by the owner |
| **Durable refusal mark** | the mark's presence | the mark is not reverted, and the zero-write rule for refusals is waived | the mark reverts and the group reopens silently. The mark needs its own copies |
| **Repeated rewrites as depth** | none beyond the checks | reading A of previous durable content | reading B makes the writes worth nothing |

### 5.1 Pricing the viable option

A cap `m` needs `m + 1` independent copies of every protected item, or an
ordering barrier plus redundancy. The `m = 1` designs are those of the
[earlier paper](q6-q7-decision.md#5-pricing) (A2: one flush and 4 KiB per
commit, P2: 8 KiB, B2: 12 to 16 KiB), with the same misses against the
deterministic limits and the same memory, read and capacity results. For
`m = 2` the only design reasoned here is a **triple copy (B3)** of every
descriptor, image and tail, written in the same flush as the original. It is
**reasoned arithmetic from the same basis, not executed and not modelled**:

| Quantity | Control | B2 (`m = 1`) | B3 (`m = 2`, estimate) |
| --- | --- | --- | --- |
| 4 KiB `fsync` bytes, flushes | 20 KiB, 2/1 | 36 KiB, 2/1 | 52 KiB, 2/1 |
| `fdatasync` | 16 KiB | 28 KiB | 40 KiB |
| 128 KiB overwrite | 144 KiB | 160 KiB | 176 KiB |
| Rename | 16 KiB | 32 KiB | 48 KiB |
| Tail writes per publication | 1 | 2 | 3 (+8 KiB per publication over the control) |
| Ring copy `R` (`J = 512`) | 510 | 254 | 168 (`floor((J - 6) / 3)`) |
| Two maximal transactions fit | yes | no | no, needs `J >= 1,512` |
| Working memory bound, `J = 512` | 2,121,792 B | 1,085,456 B | about 748,160 B (`T = 1`, `I = 167`, 12 pages assumed) |

All three keep the 256 MiB pin and 512 MiB read ceilings in the same
arithmetic. B3 fails the byte rows by 24 to 32 KiB, fails the two-maximal
rule at `J = 512`, and still fails the **literal** policy by the argument of
section 4 (a fourth interval). A parity design for `m = 2` (three descriptor
copies and two parity blocks) is not evaluated.

### 5.2 Recommendation

**Recommend: ask the owner to restate Q6 as a cap `m` on outstanding damage
with an explicit repair boundary, before choosing a mechanism.** Adopt `m = 1`
and "completed recovery" meaning that the final recovery tail flush returned,
which is the G2 reading, as the working statement. The reasons: the literal
policy cannot be certified by any design over ordinary journal blocks
(section 4), and a cap states the same intent as an assumption the owner can
see, price and test, with a defined failure mode. Mechanism (A2, P2 or B2)
then follows, ranked as in the earlier paper, and Q7 stays separate.

**Strongest counterexample.** A refusal leaves the damage outstanding, and
interrupted recoveries never complete one. Under `m = 1`, a group that
refuses (or whose recovery is cut at every open) keeps its one outstanding
fault. **Nothing stops a second fault while it sits refused**, and the next
open then sees bytes that may equal an ordinary cut (Examples 2 and 3). The
cap holds across such histories only as an external assumption that no second
fault arrives while repair is blocked. The filesystem can verify nothing about
it, and its failure is a silent loss. The owner must accept that, narrow
"restart" to completed recoveries, or give the refused group a durable
protected mark, with its own failure scope.

### 5.3 Minimal unresolved owner decisions

1. **Which histories are admitted.** F-interval with any open (the literal
   reading), or a cap `m` with a named repair boundary, and the value of `m`.
2. **Whether a refusal ends the history.** If it does not, a refused group is
   exposed to further faults. If a durable mark is wanted, the zero-write
   refusal rule changes, and the mark needs a failure scope.
3. **What a lost write can revert to.** Reading A or reading B of previous
   durable content, and whether any block class is exempt from reversion.
4. **Q7 separately.** Copies of tail slots do not settle when an older or sole
   tail may be used. The fallback table of the earlier paper stays open.

No policy change is authorized by this note.

## 6. Reproducing the evidence

### 6.1 The trace engine, pseudocode

Python 3.13.18, standard library only, deterministic. The scratch script is
`feas67.py`.

```text
Block b keeps a durable sequence v[0..n]; v[0] = blank; write(b, x) appends x.
revert(b, A): remove the last element (one step back; fails on a block never written)
revert(b, B): keep only v[0]            (any earlier content; the oldest is the worst case)
obs(dev)    = sorted list of (name, current value) for every block

decide(obs):                   # best rule over these bytes; any other rule adds false refusals or losses
    if homes hold I:            return keep
    if no valid D copy:         return end
    if no valid I copy:         return discard      # cannot install, no successor, no floor
    return install
feasible(obs) = {refuse, discard, end} + {install if a valid D and a valid I copy exist}
X allows {install if complete, discard, end}    (an ordinary cut must not refuse)
Y allows {install, refuse}                      (acknowledged history)
conflict(obs) iff  X-allowed  intersect  Y-allowed  intersect  feasible(obs)  is empty
```

Histories are ordered lists of `revert` calls, each followed by a recovery cut
at the fence (no change). Example 5 additionally writes `H = I` between two
reversions. Example 4 uses blocks `N0..N2`, `Told`, `Dt`, `It`. The tables of
section 2 are the engine's printed output.

### 6.2 Commands and inputs

```text
python3 feas67.py            # all examples; no input files, no arguments
python3 pair67.py            # Example 0, from the PR 41 scratch files (q67 model)
python3 xor2.py              # needs addr_check.py in the same scratch tree; no arguments
python3 mem2.py              # no arguments
```

`xor2.py` executes the part of `addr_check.py` before its line
`bm = envelope` for the CRC32C and envelope helpers. `mem2.py` prints the
twelve working-memory rows of the earlier paper. The predictions are in
`pred.md`, written before `feas67.py` ran. Every result matched.

```text
d7e8084ad4bbbc40387a4f2673a5863c13639e1aa55b957ff1026265ae509df9  feas67.py
a76a7ec91ff351f43a01518ac321c3d20c939a8041c1a7dfc237851eb4eb7434  pred.md
a7aa7102def86fcda7476219b4813c7da9289583fcea2073d3cadafcc6c42e8b  pair67.py
399b1c37f3dd588f9c3a67d171e841c1e8c5acdb05b5bf727d36de8cebb4a5dd  mem2.py
166d204ae0faa1ecff52fe11c7dff05f9ea656305fae1ed9f2ddd8ce00290f09  xor2.py
```

### 6.3 Executed, reasoned, assumed

| Item | Status |
| --- | --- |
| Examples 0 to 5, repeated-write depths, the cap check | **Executed** (scratch engine, and the PR 41 model for Example 0) |
| The argument of section 4 | **Reasoned**. It is an argument over the premises, not a mechanized proof |
| B3 pricing and the `m = 2` capacity | **Reasoned** arithmetic, not executed, memory pages assumed |
| Reading A and reading B of previous durable content | **Assumed**: neither is a stated device guarantee |
| Homes outside the fault scope | **Assumed**: a decision of the policy, not a guarantee |
| The abstraction of a completed recovery as `H = I` | **Abstraction**: no floor record, checksums or final tail fields |
| Torn ring blocks, hybrid images, more than one group | **Not modelled** |

**Limits.** The engine is a few dozen lines and one transaction. It shows the
argument's mechanics on small layouts. It does not search, so it does not show
that no other rule exists, and the argument is what covers that, within its
scope.
