# AFS-FORMAT1 · Q6 feasibility across interrupted recoveries

**Decided on 2026-12-25.** The owner chose a fault scope that ends at a completed
recovery: [decision and evidence](q6-q7-outcome.md). The text below is the note
as it was reviewed.

**Design analysis, 2026-12-21, revised after the review of PR #42. Nothing
here is approved.** This note supports an owner decision. It follows the
[Q6 and Q7 decision paper](q6-q7-decision.md) (merged in PR #41) and changes
none of its results. Q6, Q7, hybrid eligibility, META1, META2a and the format
freeze stay open. The accepted policy, the Q8 retention decision, the
recovery fence and every guardrail are unchanged. No codec, code, dependency,
CI or device change is proposed. All programs ran in a scratch directory
outside the checkout.

## Short answer

**Question.** Can a design based entirely on ordinary journal blocks meet the
accepted policy across arbitrarily many interrupted recoveries?

**Not under the literal reading, given the premises of
[section 4](#4-the-finite-reversion-argument).** Let `B` be the set of
physical block addresses at which the acknowledged observation differs from an
ordinary observation, and let `L` be the number of fault events in a jointly
legal sequence that transforms the first into the second, with no durable
repair in between. If one added fault per restart interval may run for `L`
intervals, the two histories become byte-identical, recovery cannot separate
them, and the two requirements are disjoint. This is a statement about the
listed premises. It is not a theorem about storage protocols in general.

- `L = |B|` when each differing block reverts in one independent step.
  `L = sum of d_b` when block `b` needs `d_b` predecessor steps that compose
  independently.
- **Simple replication adds events.** `r` copies of every protected block
  against the pre-commit state give `L = 2r` for one descriptor and one image.
  Against a shorter ordinary cut that kept every descriptor, losing the `r`
  image copies suffices. This is a statement about those constructions, not a
  lower bound for every mechanism: a refusal is a permitted safe outcome of
  Q6, and the argument does not show that every mechanism needs `m + 1`
  copies or an ordering barrier.
- **Which premise an option breaks decides the answer** ([section 5](#5-options-and-recommendation)):
  a bound on damage between completed repairs, a durable refusal mark,
  evidence outside the fault scope, or a stated limit on what a lost write can
  revert to.

**Recommendation.** Do not certify any candidate under the literal policy.
Ask the owner to choose among the alternatives of
[section 5](#5-options-and-recommendation), each of which adds a named
external assumption, or to keep the literal policy as an uncertified goal. An
event limit of one between completed recoveries, as in G2, needs the owner's
explicit acceptance of a weaker guarantee. Mechanism choice and Q7 stay
separate.

## 1. The state visible on reopen

### 1.1 What recovery can use

A reopen reads **visible bytes**: the volume header, the tail slots and any
copies, the ring, a candidate's witness blocks, the homes and the data blocks.
After a kernel crash the cache survives, so visible bytes may exceed durable
bytes, and a later power failure can drop any permitted subset of them, **even
after a recovery that refused and wrote nothing**. That is why the recovery
fence flushes before the first write.

Recovery is a function of the visible bytes and of the instant at which it is
cut. These are **not evidence**: the caller's knowledge that a commit
returned (a lost reply is ordinary), a label in a model or test, and a
volatile record of a previous open such as "this group refused last time".

### 1.2 Recovery order, and what an example chooses

1. **Phase 1 is read-only.** Classify, and reserve every resource and counter
   increment before the fence. **A refusing group issues zero writes and zero
   flushes.**
2. **The fence begins phase 2.** One flush before the first write.
3. Optional floor record, homes, then the final tail, each flushed.

A failed or interrupted flush can leave **any permitted subset** of its
writes durable. Cuts at the recovery fence here leave no new durable bytes.
An interrupted commit flush can leave a nonempty subset, as specified in
each history. Power cuts in these examples leave no surviving cache ambiguity.

**What can separate observations.** Reads and comparisons are functions of the
bytes. Valid reverted content can sometimes be detected from *other* evidence
in the bytes (a witness above the tail, a larger sequence at the expected
position, a mirror that disagrees). It is undetectable only when the other
bytes are consistent with an ordinary history, and
[section 4](#4-the-finite-reversion-argument) constructs observations of that
kind. A destroyed block can also support a refusal.

### 1.3 Histories the policy admits

The [policy](format1.md#journal-damage-after-acknowledgement) says "at most
one fault between two restarts", and that a fault replaces one ring block or
tail slot "with garbage or with its previous durable content". It leaves these
points open, and each reading changes the answer.

| Point | Reading | Decision needed |
| --- | --- | --- |
| Faults per history | **F-finite**: at most `f` in all. The model checked `f = 1` (F1) | Whether the guarantee is for `f = 1` only |
| | **F-interval**: at most one per restart interval, unlimited intervals | The literal reading |
| When a further fault is allowed | In PR #41 an interval runs from one crash to the next, including a crash during recovery. A fresh crash after a refusal can start another interval if the history continues | Whether the history continues after refusal, and whether reopening alone can start a fresh interval |
| | **G2** retains the per-interval limit and also requires a completed recovery between faults | Whether to add this condition |
| Previous durable content | **A**: the block's immediate predecessor in its durable sequence | The storage guarantee ([section 3](#3-what-a-lost-write-can-revert)) |
| | **B**: a permitted earlier value, the pre-commit one at the extreme | |

Ordinary crashes stay usable under all readings: partial persistence of an
interrupted flush (any subset, a tail or witness block may tear), a lost reply
and a kernel crash followed by power loss. The external `DATA_CHECK` window is
separate and unchanged.

### 1.4 The starting state of the copy examples

Examples 1 to 3 and 5 use one group with an empty ring, blank targets,
unchanged homes, no floor, no successor and no checkpoint. The **abstract
start** (the one the scratch engine used) has `T(k = 1, c = 1, e = 0)`. For a
writer after the first writable recovery, use the **reachable prefix** of
Example 4 with `T(2,1,1,0)` selected and an epoch-1 descriptor in both
histories. The tails stay fixed, and the same counts apply by reasoning: the
copy engine does not model tails, and the counts depend only on the `D` and
`I` blocks. One
transaction `t = 2` has a descriptor `D` and one indispensable metadata image
`I`. In a layout with `r` copies, `D` and `I` are written to `r` separate
blocks each (`D0 .. Dr-1`, `I0 .. Ir-1`) in the **same** payload flush. No
data blocks, no external-data fault, no later transaction. Example 4 has its
own start state, and it supersedes the tail case of the first revision.

## 2. Executed examples

Each example gives the start state, the ordered steps, the prediction written
before the run and the observation. `.` is a blank block, `d` and `i` are valid
copies. "Cut at the fence" is a power cut with the empty subset persisted, so
nothing changes.

### 2.1 Example 0: the control from PR #41

`pair67.py` of the earlier paper was rerun unchanged
([section 6.3](#63-executed-reasoned-assumed)). Its B2 row
uses two images. Both copies of `I2` survive and both copies of `I1` are
absent. Example 1 isolates the missing item in a one-image layout.

```text
A2: durable observations identical: True; action on X: discard; action on Y: discard
B2: durable observations identical: True; action on X: discard; action on Y: discard
P2 two images: durable observations identical: True; action on X: discard; action on Y: discard
```

### 2.2 Example 1: two copies, a partial-persistence comparison

Layout `D x2, I x2`. The ordinary comparison `X'` is a cut that persisted both
descriptor copies and no image copy. Against `X'`, `|B| = L = 2` (the two
image copies). Against the blank pre-request state, `|B| = L = 4`.

| Step | Event | `D0 D1 I0 I1` | Recovery if it ran |
| --- | --- | --- | --- |
| 0 | Acknowledged | `d d i i` | install |
| 1 | Fault 1: `I1` reverts. Cut at the fence | `d d i .` | install |
| 2 | Fault 2: `I0` reverts. Recovery runs | `d d . .` | discard |
| X' | Ordinary cut, descriptors only | `d d . .` | discard |

**Observed:** identical bytes. `X'` requires the incomplete newest uncovered
transaction to be discarded and must not refuse. The acknowledged history
requires an install or a refusal. `install` is infeasible, so no action
satisfies both. This agrees with the PR #41 B2 row.

### 2.3 Example 2: three copies, the same comparison

Layout `D x3, I x3`, `X'` persisted all `D` copies and no `I` copy, so `L = 3`.

| Step | Event | `D0 D1 D2 I0 I1 I2` | Recovery if it ran |
| --- | --- | --- | --- |
| 0 | Acknowledged | `d d d i i i` | install |
| 1 | Fault 1: `I2` reverts. Cut at the fence | `d d d i i .` | install |
| 2 | Fault 2: `I1` reverts. Cut at the fence | `d d d i . .` | install |
| 3 | Fault 3: `I0` reverts. Recovery runs | `d d d . . .` | discard |
| X' | Ordinary cut, descriptors only | `d d d . . .` | discard |

**Observed:** steps 1 and 2 are not conflicted. Step 3 equals `X'` byte for
byte. **This establishes a failure for this schedule and this construction.**
Against the pre-request state, all six blocks differ and `L = 6`.

### 2.4 Example 3: a refusal rule and the next open

Rule R*: refuse while between one and `r - 1` copies of `I` are valid.

| Observation | Result |
| --- | --- |
| `X''`: ordinary cut persisting `D x3` and `I0, I1` (`d d d i i .`) | **refuse: a false refusal on an ordinary cut** |
| Y after faults 1 and 2 | refuse, no write |
| Y after fault 3 | `d d d . . .`: the rule says discard, and the loss is silent |

Each refusal changed no byte. If the policy lets the refused group be reopened,
a further power cut can start a new interval before that open. If refusal
permanently ends the history, that continuation is excluded. Enforcing a
permanent stop across restarts requires an external rule or durable evidence.

### 2.5 Example 4: Q7 with a reachable history

This replaces the first revision's tail case, which started from a tail that
cannot follow format. **Variant:** metadata-only, so it is distinct from the
external-data T3 case of [PR #40](https://github.com/umutdenizbalkan/AstraFS/pull/40).

**Notation.** `T(k, c, e, a)` is a tail publication with counter `k`, installed
sequence `c`, epoch `e` and floor `a`. The next position is unchanged and the
chain is zero in every tail. Tail slot `A` holds even `k` and `B` odd `k`.
Each slot has three copies (`A0..A2`, `B0..B2`) with **logical replica
addresses**, so the copies of one publication are byte-identical. Unmentioned
blocks, including the homes, are equal in every history.

**Common prefix.** Format writes `B0..B2 = T(1,1,0,0)` and leaves `A0..A2`
blank. The first writable recovery accepts nothing, fences, and publishes
`T(2,1,1,0)` in `A0..A2`. The writer uses epoch 1.

| History | Steps | Required outcome |
| --- | --- | --- |
| **Ordinary** | Commit `t = 2` with `D(e = 1, seq = 2)` and one image `I(gen 2)`. Persist all three copies of each. Acknowledge. Power cut before any checkpoint | **Install** (the acknowledged transaction). A typed refusal is not allowed for an ordinary history |
| **Retired** | From the prefix, persist all `D` copies and **no** `I` copy. Power cut. Next open: `D` valid, no image, no successor, no floor: **discard**. Fence, publish `T(3,1,2,0)` in `B0..B2`, flush. Reuse sequence 2 and the positions: persist identical image bytes `I` in each copy and no replacement descriptor. Power cut | **Do not install** the epoch-1 `D`. It stays retired under epoch 2 |

The incomplete `t` becomes complete only after the reuse: its descriptor
survives and the identical image bytes now sit at its image positions.

**Reversions.** In the retired history, one fault per interval reverts one
`B` copy to its own previous durable content `T(1,1,0,0)`. Recovery is cut at
the fence after the first and the second fault. The highest valid publication
stays `k = 3` while any new `B` copy survives. After the third loss every `B`
copy is back at `k = 1` and the selected tail is `A` at `k = 2`.

**Compared observation:** all six tail blocks, all `D` and `I` copies, the
cursor, the chain and the homes. Executed in scratch with predictions first
(`feas2.py`):

```text
format: decision end (tail k=1 e=0)    ordinary: install (tail k=2 e=1, D epoch 1)
retired, first open: discard (tail k=2 e=1, D epoch 1, no image)
retired, after reuse: end, D epoch 1 retired under tail epoch 2 (tail k=3)
orders B0-B1-B2, B0-B2-B1, B1-B0-B2, B1-B2-B0, B2-B0-B1, B2-B1-B0:
  after 1, 2 losses: end;  after 3 losses: observation equals ordinary: True; decision install
orders with equality after the third loss: 6 of 6;  after one loss: False
```

**Observed:** equality in all six orders. The ordinary history requires
installation, and installing the retired descriptor violates Q7. A typed
refusal cannot serve the ordinary history. **Tail copies move the conflict by
one fault per copy. They settle nothing about when an older or sole tail may be
used** ([tail fallback](format1.md#tail-fallback)).

**Abstractions (exact).** The decision function takes the highest `k` among
the six tail blocks, requires copies of one `k` to be equal (true by
construction), and compares the descriptor's epoch with the selected tail's.
Copy equality is tuple equality. The envelope, volume, group, level, C1 to C8
and the adjacent-publication pair predicate are not evaluated. The recovery
steps of the retired history (discard, fence, publish) are scripted writes. Only
the decisions at each observation are computed. **Executed comparisons:** the
six-order equality above, the intermediate decisions, and the one-loss
inequality. **Not executed:** the pair predicate between the two slots, the
floor rules, and the first writable recovery's own checks.

The first revision's abstract tail experiment (`feas67.py` T7: three copies of
one newest tail beside an older tail, without the format and recovery prefix)
remains in the scratch record and is **not** a reachable history. It is not
cited above.

### 2.6 Example 5: a recovery that completes

The three-copy history of Example 2, except that after fault 2 recovery is
**not cut** and actually completes while `I0` is still available.

| Step | Event | Bytes |
| --- | --- | --- |
| 2 | after two faults | `d d d i . .`, install feasible |
| 3 | recovery completes and writes the home `H = I` | homes changed |
| 4 | **the third fault is delayed until afterwards** and reverts `I0` | `d d d . . .`, homes still `I` |

**Observed:** the bytes differ from `X'` in `H` only. The engine writes only
`H`, so the comparison is limited to `H`. That the final recovery tail's flush
also returned, and that this makes the installed state independent of the ring,
is **protocol reasoning**, not an executed check. The premise this breaks is
that no durable repair intervenes.

### 2.7 Example 6: subsets of distinct blocks

For one acknowledged `D` and `I` in `r` copies each, enumerate the subsets of
the `2r` distinct physical blocks reverted to blank, with every earlier
recovery interrupted and the rule of
[section 6.1](#61-the-trace-engine-pseudocode). Subsets, not permutations.
Predicted and observed:

| `r` | Losses | Subsets | Install | End (all `D`) | Discard (all `I`) |
| --- | --- | ---: | ---: | ---: | ---: |
| 2 | up to 1 | 5 | 5 | 0 | 0 |
| 2 | exactly 2 | 6 | 4 | 1 | 1 |
| 3 | up to 2 | 22 | 22 | 0 | 0 |
| 3 | exactly 3 | 20 | 18 | 1 | 1 |

A breach of the bound can cause a silent loss. It does not follow that every
fault pattern does: 18 of 20 three-loss subsets still install. With three
losses the installing subsets keep a `D` copy and an `I` copy.

## 3. What a lost write can revert

### 3.1 Destroy against revert

A destroyed block fails its checks, and an invalid block can still be
evidence: a descriptor position holding garbage beside valid later history
supports a refusal. A reverted block holds an older value that may pass every
check. Whether it is detectable depends on the other bytes, as in
[section 1.2](#12-recovery-order-and-what-an-example-chooses).

### 3.2 Previous durable content (hypothetical semantics)

For a block `b` let its durable sequence be `v0, v1, ..., vn`: `v0` is the
content before the first write and `vi` the content after the `i`-th write
whose flush returned. The policy does not say what a lost write returns. These
are two **hypothetical** storage semantics, and neither is a stated device
guarantee.

- **Reading A.** A fault event moves the block to its immediate predecessor.
  A block with `d` predecessors needs `d` events to reach `v0`.
- **Reading B.** A fault event moves the block to a permitted earlier value.
  An arbitrary earlier value need not be the oldest. The engine selects one
  permitted target, the pre-commit value.

**Writing a block again with the same bytes does not necessarily create
another durable version.** If a device does keep one, reading A makes the
sequence longer. Example, from `feas2.py`, with one address written three
times with identical bytes:

| Reading | `\|B\|` | Fault events to blank | Visible change per event |
| --- | --- | --- | --- |
| A | 1 | 3 | none, none, **yes**: the first two events change only hidden history |
| B (target: the pre-commit value) | 1 | 1 | yes |

This is why the argument counts **fault events** `L` and not blocks `|B|`.

### 3.3 What the commit's own blocks revert to

A block written for the first time by the commit has `v0` equal to its
pre-commit content, and an ordinary cut that did not persist it leaves exactly
that content. One reversion of such a block therefore yields a value an
ordinary cut could also have left. This is premise Q1 of
[section 4.1](#41-definitions-and-premises) for the commit's own blocks.

## 4. The finite-reversion argument

### 4.1 Definitions and premises

An **observation** is the readable bytes at every physical block address.
Let `A` be the observation after a successful acknowledged commit of a
**nontrivial, caller-selected change** (for example a rename), and let `O` be
the observation of an ordinary history that a crash **before the change was
requested** leaves. Let `B` be the set of physical block addresses where `A`
and `O` differ. Let `L` be the number of fault events in a sequence `sigma`
that transforms `A` into `O`.

- **Q1 (jointly legal sequence).** `sigma` is jointly legal: each event falls
  in its own restart interval, applies to the state the earlier events left,
  and the **hidden device history** needed for each later reversion exists
  (under reading A, the required predecessors were durably written).
- **Q2 (no repair).** After each of the first `L - 1` events, recovery is
  interrupted before any durable change, with the empty subset persisted, or
  it refuses with zero writes and the group is opened again. The fate of a
  refused group is part of the premise: a refusal that ends the history ends
  the argument. No durable repair intervenes.
- **Q3 (a clean comparison).** Power cuts leave equal readable and durable
  contents, resources are adequate, there is no external-data record, and the
  future successful I/O is the same in both histories.
- **Q4 (disjoint requirements).** In `O`, correct recovery must preserve the
  old state, may neither invent the change nor refuse. In the acknowledged
  history, keeping only the old state would violate Q6, and only an install or
  a typed refusal is allowed. The two allowed sets are disjoint.
- **Q5 (recovery reads bytes).** Recovery is a function of the observation
  and the cut point.

For independently reversible blocks with one step each, `L = |B|`. If block
`b` needs `d_b` predecessor steps that compose independently,
`L = sum of d_b`.

### 4.2 The argument

After fault `L`, the observation equals `O` (Q1, Q2). Interrupt each earlier
recovery as in Q2. After fault `L` let recovery actually finish or refuse. By
Q5 its action on the two histories is the same. By Q4 no action is allowed in
both. Therefore **under Q1 to Q5 no recovery rule is correct for both
histories**, however large the finite `L`.

### 4.3 Ordinary comparisons shorter than the theorem's

For each comparison, `B` contains exactly the addresses whose observed bytes
differ. Writing the original bytes back to an address leaves it outside `B`.
In Examples 1 and 2 every target changes against the blank pre-request
state. Against the cut that kept all descriptors, only the images differ.
Reaching the pre-request state is sufficient for a conflict. A shorter
sequence can reach a different ordinary observation with disjoint outcomes.

| Construction | Against the pre-request state | Against a shorter ordinary cut |
| --- | --- | --- |
| `r` copies of `D` and of `I` | `L = 2r` (4 for `r = 2`, 6 for `r = 3`) | cut kept every `D` copy: `L = r` (the image copies) |
| A2 witness, PR #41's two-image direct trace | witness, `D`, `I1` and `I2` | cut kept `D` and `I2`. Revert the new witness and `I1`, `L = 2` |

**"One interval per copy" holds for these constructions only.**

### 4.4 Which premise each option breaks

| Premise | Option that breaks it | Note |
| --- | --- | --- |
| Q1 | a bound excluding every sequence to the ordinary observation, or a distinguishing block no allowed sequence can revert to its ordinary value | A protected block still contributes to the observation. Its bytes prevent equality |
| Q2 | a completed recovery between faults (Example 5). A durable refusal mark | the mark is a write, it must become durable before the next interruption, it can itself revert, and it cannot fix ordinary false refusals. It conflicts with the zero-write rule for refusals |
| Q3 | none of interest: a cache ambiguity can only add histories | |
| Q4 | none: it follows from the policy | |
| Q5 | a trusted observation outside all the block bytes in section 4.1, such as an independently read device counter | It must be available on reopen and distinguish the histories. Expanding the observation to include it brings the question back to Q1 |

A refusal does not help in itself. Q6 allows it, but at observation `O` an
ordinary history must be served, so a rule that refuses `O` has false refusals,
and a rule that does not refuse it loses the acknowledged transaction.

**Scope.** This applies to designs whose evidence of an acknowledged commit is
held entirely in blocks that lost writes can revert, under Q1 to Q5. A device
that offers an atomic non-revertible counter, a write that survives later
reversion, or a bounded count of reversions per region changes Q1 or Q5.

## 5. Options and recommendation

For each option, "verified" is what the filesystem can check from bytes and
"assumed" is what it cannot.

### 5.1 Three bounds that admit different histories

| Alternative | Bound | Example of a history it admits but another excludes |
| --- | --- | --- |
| **A. Simultaneously damaged addresses** `<= m` | count distinct addresses whose current bytes differ because of added faults. For comparison, track the same actual writes and persistence outcomes at each address with the added faults omitted | An ordinary partial flush consumes no allowance. Two reversions at the same address use two events and affect at most one address. Under reading A they can leave no visible change |
| **B. Outstanding fault events** `<= m` | events since the last completed repair | the same address twice uses two events |
| **C. PR #41's G2 counter** | at most one event between completed recoveries. Reset when the final tail flush has returned and the group reaches the running state | PR #41 also limited the search to two faults in total and stopped on refusal. Extending this rule across more faults or repeated refusals remains a proposal |

For A and B the owner must specify whether the per-interval limit remains.
G2 retains it. **Neither a fence nor a refusal counts as a completed repair.**
An event counter can reset without establishing that protection has returned.
Each candidate must show that the resulting state tolerates the next allowed
fault, including any reliance on the latest tail. Installing at homes outside
the fault scope can remove dependence on ring images. Restoring sufficient
redundancy in fault-prone blocks can also protect an item: restoring a lost
replica re-establishes tolerance of a single missing copy while both copies
remain in the fault scope. That observation about one item proves no journal
protocol. PR #41 found no forbidden outcomes in the bounded G2 runs for A2 and
P2. B2 had no G2 run. A general restoration guarantee remains unproved.

An ordinary interrupted flush can persist all three descriptor copies before
acknowledgement and consumes zero added faults. Comparing against the last
acknowledged value instead would count three damaged addresses, which is why
alternative A compares against the same writes with the added faults omitted.

| Option | Verified | Assumed externally | When the assumption fails |
| --- | --- | --- | --- |
| **Keep the literal policy** | the earlier checks | no additional bound | Section 4 rules out designs satisfying Q1 to Q5 |
| **A, B or C** | the surviving bytes and their consistency checks | A limits concurrent damage. B limits events until the specified repair. C limits events until recovery completes. Continued protection during repeated interruptions or refusals requires the bound to hold throughout | a breach can lose acknowledged history silently, and not every pattern does (Example 6) |
| **Evidence in an exempt block** | the block's own checks | the block class never reverts | it reverts and nothing else detects it. The owner must name the class |
| **Durable refusal mark** | the mark | the mark never reverts, and the zero-write rule is waived | the mark reverts, and the group reopens as if unrefused. It needs its own copies and cannot cure false refusals |

### 5.2 Pricing a bound

For simple replication to leave a surviving copy of each item after any
`m` distinct copy losses, it needs `m + 1` copies per item. The `m = 1`
constructions are those of the
[earlier paper](q6-q7-decision.md#5-pricing). For `m = 2` the reasoned
construction is a **triple copy (B3)** of every descriptor, image and tail in
the same flush. The figures are arithmetic from the same basis, not executed
and not modelled. They check under the stated assumptions:

| Quantity | Control | B2 | B3 (estimate) |
| --- | --- | --- | --- |
| 4 KiB `fsync` | 20 KiB, 2/1 | 36 KiB, 2/1 | 52 KiB, 2/1 |
| `fdatasync` | 16 KiB | 28 KiB | 40 KiB |
| 128 KiB overwrite | 144 KiB | 160 KiB | 176 KiB |
| Rename | 16 KiB | 32 KiB | 48 KiB |
| Tail writes per publication | 1 | 2 | 3 |
| Ring copy `R` at `J = 512` | 510 | 254 | 168 (`floor((J - 6) / 3)`) |
| Fits one 250-image transaction (251 blocks) at `J = 512` | yes | yes | **no** |
| Fits two maximal transactions | yes | no, needs `J >= 1,008` | no, needs `J >= 1,512` |
| Working memory bound, `J = 512` | 2,121,792 B | 1,085,456 B | about 748,160 B (`T = 1`, `I = 167`, 12 pages assumed) |

In Example 2 B3 loses the last image copy on the **third** fault event.
The literal policy permits that schedule.
This table prices simple replication only. It is not a lower bound: the
argument does not show that every mechanism needs `m + 1` copies or an ordering
barrier. A parity design for `m = 2` is not evaluated.

### 5.3 Recommendation

**Recommend: do not certify any candidate under the literal policy. Present the
owner with the alternatives above, each with its added external assumption, and
let the owner choose.** Among the replicated layouts priced here, two copies
write fewer bytes than three. The figures do not rank all policy options. PR #41
tested the event limit of one under G2 within its search bounds. Adopting
that external limit would weaken the guarantee and needs the owner's
explicit acceptance. The accepted policy remains unchanged.
Mechanism choice and Q7 stay separate.

**Strongest counterexample.** A refused group, or one whose recovery is cut at
every open, never completes a repair. Under any bound it keeps its outstanding
damage, and nothing stops the next fault from arriving while it sits refused.
The bound holds there only as an external assumption, and its failure can be a
silent loss.

### 5.4 Minimal unresolved owner decisions

1. **Which histories are admitted?** Define when an interval ends. Keep the
   interval rule alone or specify a damage or event limit. For A or B, specify
   `m` and whether the interval rule remains. B also needs a repair boundary.
   C retains the interval rule and uses the G2 completion boundary.
2. **Whether a refusal ends the history,** and whether a durable mark with its
   own failure scope is wanted, which changes the zero-write rule.
3. **What a lost write can revert to:** reading A or B, and whether any block
   class is exempt.
4. **Q7 and the mechanism** remain separate decisions.

No policy change is authorized by this note.

## 6. Reproducing the evidence

### 6.1 The trace engine, pseudocode

Python 3.13.18, standard library only, deterministic.

```text
Block b keeps a durable sequence v[0..n]; v[0] = blank; write(b, x) appends x.
revert(b, A): remove the last element    (one step back; needs a predecessor)
revert(b, B): keep only v[0]             (a permitted earlier value; here the pre-commit one)
obs(dev)    = sorted (name, current value) over every block

decide(obs):                              # copy examples
    if homes hold I:       keep
    if no valid D copy:    end
    if no valid I copy:    discard        # install infeasible, no successor, no floor
    return install
decide_tail(obs):                         # Example 4
    k, c, e, a = max over the six tail blocks
    D = first valid descriptor copy; if none: end
    if D.epoch < e:        end (retired)
    if an I copy is valid: install
    return discard
allowed(ordinary O)       = { preserve old state }     # no refusal, no invented change
allowed(acknowledged)     = { install, refuse }
conflict(obs) iff  allowed(O) intersect allowed(ack) intersect feasible(obs) is empty
```

Histories are ordered lists of `write` and `revert` calls. The tables of
section 2 are the printed output.

### 6.2 Commands and inputs

```text
python3 feas67.py   # first revision: Examples 1 to 3, repeated writes, completed recovery
python3 feas2.py    # this revision: Examples 4 and 6, repeated-write visibility, delayed third fault
python3 pair67.py   # Example 0, from the PR 41 scratch files (q67 model)
python3 xor2.py     # PR 41 clarification; reads helpers from addr_check.py before its line "bm = envelope"
python3 mem2.py     # PR 41 working-memory rows
```

The commands above take no arguments. The PR #41 control uses the q67 model,
and `xor2.py` reads helpers from `addr_check.py`. The earlier paper records
their hashes in section 4.10. Predictions are in `pred.md` (first revision)
and `pred2.md` (this one), each written before its script ran, and every
prediction matched.

```text
d7e8084ad4bbbc40387a4f2673a5863c13639e1aa55b957ff1026265ae509df9  feas67.py
c91ecfc888c9bc5403b7c16d4477ad44ad158b9803ccc1e3e710072a6041c516  feas2.py
a76a7ec91ff351f43a01518ac321c3d20c939a8041c1a7dfc237851eb4eb7434  pred.md
590c2e37229ee1e1ed7b202ee3d7de58dd774b4a014315801d49b94df275bbd9  pred2.md
a7aa7102def86fcda7476219b4813c7da9289583fcea2073d3cadafcc6c42e8b  pair67.py
399b1c37f3dd588f9c3a67d171e841c1e8c5acdb05b5bf727d36de8cebb4a5dd  mem2.py
166d204ae0faa1ecff52fe11c7dff05f9ea656305fae1ed9f2ddd8ce00290f09  xor2.py
```

### 6.3 Executed, reasoned, assumed

| Item | Status |
| --- | --- |
| Examples 0 to 6, the repeated-write counts, the subset enumeration | **Executed** in scratch (Example 0 with the PR 41 model) |
| Example 4's six-order equality | **Executed**, under the abstractions listed there |
| Example 5's `H` comparison | **Executed** for `H` only. The final-tail flush is **protocol reasoning** |
| The argument of section 4 | **Reasoned**, over stated premises, not mechanized |
| B3 pricing and capacity | **Reasoned** arithmetic, memory pages assumed |
| Reading A and reading B | **Assumed**: neither is a stated device guarantee |
| Homes outside the fault scope | **Assumed**: a policy decision, not a guarantee |
| A reset restores protection | modelled for A2 and P2 in PR #41's bounds only. **Unproved** for B2, for repeated refusals and beyond the bounds |
| Torn ring blocks, hybrid images, more than one group | **Not modelled** |

**Limits.** The engines are small and cover one transaction. They show the
mechanics on particular layouts and schedules. They do not search, so the
argument, within its premises, is what covers other rules.
