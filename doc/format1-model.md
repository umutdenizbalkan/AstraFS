# AFS-FORMAT1 · Restart model

**Review follow-up, 2026-12-21. Evidence for A1, which the owner accepted
on 2026-12-21.** This page records a small state model behind the replay
rules of [amendment A1](format1.md#a1-review-follow-up). The sections up to
[provenance](#provenance) are the original results, unchanged. The
[decided rules](#decided-rules-2026-12-21) extend the model to R2 and F1
as specified and add tail faults. It checks rules, not code. No encoder,
replay or FSCK for format 2 exists. Each program ran as a temporary Python
program outside the checkout. None is part of the repository, and the
repository gains no code, test or CI change.

## Questions

1. **Discarded history.** Can a transaction that replay discarded return
   later? ([discarded history](format1.md#discarded-history))
2. **Partial installation.** Can homes hold part of a transaction that
   replay then discards, after a checkpoint or a replay was interrupted?
   ([install evidence](format1.md#install-evidence))
3. **Chain conflicts.** Can the writer and replay rules produce a
   [chain conflict](format1.md#predecessor-chain) with honest flushes?
4. **Refusals.** Does every refusal write nothing, and does the same image
   always give the same classification?

## Assumptions

- **Volume.** One group with two tail slots, a mapping home M, a bitmap
  home B, a ring of six blocks, nine in run B4, and three data blocks P0
  to P2. Two files, each one block long.
- **Operations.** Each commit is a copy-on-write write of one file. It
  allocates the lowest free block that no live data-check transaction
  holds, writes the data, and logs one descriptor with two images, the
  whole mapping and the whole bitmap. Commits use either order: two
  flushes, or one with `DATA_CHECK`. All writes carry the same bytes, so a
  later write can repeat the bytes an earlier one intended.
- **Checks.** Equal content gives equal checksums, and any other change
  fails. A chain names the content of the previous descriptor. A data check
  compares the block's bytes with the bytes the item expects, as a digest
  under the item's own binding would. No collisions occur.
- **Device.** Writes enter a volatile cache. A flush makes every cached
  write durable before it returns. A power loss keeps any subset of cached
  writes, each whole or torn. A kernel crash keeps the cache, so replay may
  read blocks that are not yet durable, and a later power loss can still
  drop them.
- **Faults.** At most one, injected while the system is down: garbage in
  one ring or data block, or a lost write that returns that block to its
  previous durable content. They stand for damage after a flush and for a
  device that broke its flush promise.
- **Excluded.** Damage to tails and homes, several groups, hybrid images,
  read I/O errors, transactions of other sizes, ring-bound accounting and
  real block encodings.

## Transitions

| Transition | Steps | Crash points |
| --- | --- | --- |
| Two-flush commit | data; flush; descriptor and two images; flush. Acknowledged at the second flush | before each flush |
| Data-check commit | data, descriptor and two images; flush. Acknowledged at the flush | before the flush |
| Checkpoint | homes of all committed transactions; flush; next tail; flush | before each flush |
| Checkpoint with F1 | tail with the install floor; flush; then as above | before each flush |
| Crash | power loss with any subset of cached writes, whole or torn, or a kernel crash that keeps the cache | while idle or at any crash point above |
| Fault | one garbage or lost-write fault on a ring or data block | while down, at most once |
| Replay | classify from the bytes read; on refusal stop with no write; else run the variant's writes and flushes, then resume the writer | before each flush |

The writer runs only after replay has written its tail and flushed. After
a completed replay, transactions it did not accept leave the history.

## Variants

| Variant | Replay rules |
| --- | --- |
| V0 | The specification before A1: a chain mismatch ends the scan; replay installs, flushes, writes the tail and flushes |
| V1n | V0 with chain conflicts refused and a flush before replay's first write |
| V1 | V1n with R1: zero the discarded descriptor |
| V1e | V1n with R2: an epoch in tails and descriptors |
| V1s | V1n with the discarded positions skipped instead |
| V2 | V1 with F1: an install floor in the tail before any home write |
| V2e | V1e with F1 |

## Properties

- **Resurrection.** A replay accepts a transaction whose state is not in
  the history that the last completed replay left.
- **Mixed homes.** After a completed replay the homes differ from the state
  that its tail claims, for example part of a transaction it discarded.
- **Acknowledged loss.** A completed replay ends before the newest
  acknowledged transaction. The data-check window counts separately: only
  the newest acknowledged transaction is lost, after damage to its data.
- **Chain conflict.** A replay finds a valid descriptor with the expected
  sequence and another chain at the expected position.
- **Refusal.** A replay refuses. Without a fault, any refusal is a defect.

The model asserts on every refusal that replay wrote nothing and that a
second classification of the same bytes is identical.

## Results

### Runs

| Run | Bounds | Variants |
| --- | --- | --- |
| A3 | Ring of 6 blocks, at most 3 commits in either order, 2 crashes and 1 fault of either kind | V0, V1n, V1, V1e, V2, V2e |
| W3 | Ring of 6 blocks, at most 3 data-check commits and 3 crashes, no fault | V1, V1e, V1s |
| B4 | Ring of 9 blocks, at most 4 commits in either order and 2 crashes, no fault | V0, V1, V1e, V2e |

Each run visits every reachable state within its bounds once. A count is
the number of distinct states at which a replay met the property. It
shows that a case is reachable, not how likely or costly it is.

### Without a fault

| Variant | A3 states | W3 states | B4 states | Findings without a fault |
| --- | --- | --- | --- | --- |
| V0 | 13,842,168 | not run | 8,855,560 | Resurrection: 128 in A3, 644 in B4. Mixed homes: 55,840 in A3, 398,432 in B4 |
| V1n | 11,426,788 | not run | not run | Resurrection: 128 in A3 |
| V1 | 9,680,476 | 1,121,527 | 5,365,476 | None |
| V1e | 13,045,212 | 1,760,369 | 8,922,196 | None |
| V1s | not run | 2,149,629 | not run | Resurrection: 784 in W3 |
| V2 | 9,699,912 | not run | not run | None |
| V2e | 13,718,024 | not run | 9,746,164 | None |

The A3 state counts include the states with a fault. No run found a chain
conflict, a refusal or a lost acknowledged transaction without a fault.
No run found a descriptor with a newer sequence at the expected position.

### With one fault

These are the A3 results. Each cell sums garbage and lost-write faults by
the kind of block hit: data, descriptor (desc) or image (img). "Torn" is a
lost write that returned a torn block to its earlier content.

| Variant | Resurrection | Mixed homes | Acknowledged loss outside the window | Loss in the data-check window |
| --- | --- | --- | --- | --- |
| V0 | data 1,784, desc 780, img 2,248, torn 364 | data 312,404, desc 403,808, img 681,528, torn 72,752 | desc 404,712, img 615,524 | data 161,700 |
| V1n | data 1,784, desc 780, img 2,248, torn 364 | data 73,688, desc 184,432, img 279,912 | desc 353,760, img 559,412 | data 146,952 |
| V1 | desc 496 | data 90,588, desc 208,928, img 347,088 | desc 362,488, img 659,152 | data 171,576 |
| V1e | None | data 80,072, desc 204,528, img 303,288 | desc 411,480, img 624,332 | data 164,980 |
| V2 | desc 1,120 | None | desc 156,728, img 282,880 | data 74,392 |
| V2e | None | None | desc 198,464, img 290,528 | data 77,856 |

| Variant | Chain conflict | Covered transaction missing | Covered image failure | Image failure before a valid successor |
| --- | --- | --- | --- | --- |
| V0 | desc 28,800, scan ended | Not applicable | Not applicable | desc 2,592, img 215,744 |
| V1n | desc 49,536, refused | Not applicable | Not applicable | desc 2,592, img 189,408 |
| V1 | desc 38,016, refused | Not applicable | Not applicable | desc 2,592, img 145,984 |
| V1e | None | Not applicable | Not applicable | img 205,440 |
| V2 | desc 45,408, refused | desc 247,216 | img 421,888 | desc 2,736, img 149,696 |
| V2e | None | desc 297,040 | img 462,832 | img 260,720 |

Every outcome in the second table except the V0 conflicts is a refusal.
The last two columns of V2 and V2e are F1 refusals: the install floor
covers a transaction that replay cannot reach or whose image fails.
Refusing image failures before a valid successor predates A1.

### Counterexamples

Ring positions run from 0 to 5. Each transaction takes three positions,
so transactions alternate between positions 0 and 3. P0 to P2 are data
blocks. "Checkpointed" means the tail names the transaction.

1. **Discarded history returns (V0 and V1n, no fault).** Seq 2 is
   checkpointed. A data-check seq 3 for file 1 writes P1 and logs at
   position 3. Power loss keeps its descriptor and images but not P1.
   Replay discards seq 3 and writes a tail with the same next position. A
   new data-check seq 3 for file 0 writes the same bytes to P1 at position
   3. Power loss keeps P1 but none of the new seq 3's journal blocks. Replay
   finds the old seq 3, whose data check now passes, and accepts a
   transaction it had discarded. R1 and R2 both prevent this.
2. **Kernel crash with cached blocks (V0, no fault).** Seq 2 and seq 3 are
   checkpointed. Seq 4 writes its data and journal blocks into the device
   cache, and the kernel crashes before the flush. Replay reads seq 4 from
   the cache, accepts it and writes both homes. Power loss before replay's
   flush keeps the old mapping home but tears the bitmap home and the seq 4
   descriptor. The next replay finds no seq 4 and claims seq 3 while the
   bitmap home is torn. The first flush removes this case in every later
   variant.
3. **Partial installation, then damaged data (V1n, V1 and V1e, garbage on
   data).** Data-check seq 4 for file 1 at P0 is acknowledged. A checkpoint
   writes both homes and loses power before its tail. Replay accepts seq 4,
   installs it again and loses power before its tail. Garbage then hits P0.
   The next replay discards seq 4 as the newest data-check transaction and
   claims seq 3 while both homes hold seq 4. The model also reached the
   shape quoted in [restart case 2](format1.md#install-evidence): the
   checkpoint made only the mapping home durable, and no replay ran before
   the fault. With F1, the floor in a durable tail covers seq 4, so replay
   accepts it and reports P0 as damaged.
4. **Chain conflict after a damaged descriptor (V0, V1n and V1, garbage or
   lost write on a descriptor).** Seq 2 at position 0 and seq 3 at position
   3 are acknowledged. A checkpoint loses power before its homes and tail
   are durable. A fault destroys the seq 2 descriptor. Replay ends the scan
   at position 0 and claims seq 1, losing both acknowledged transactions.
   The writer commits a different seq 2 at position 0, and a checkpoint
   names it. The next replay finds the old seq 3 at position 3, with the
   expected sequence and a chain that names the old seq 2. V0 ends the scan
   there. V1n and V1 refuse. Under R2 the old seq 3 carries an earlier
   epoch and ends the scan as retired history.
5. **Limit of R1 (V1 and V2, a fault on a descriptor).** As in case 4,
   but the new seq 2 is byte-identical to the old one. The old seq 3's
   chain now passes, and replay accepts history that the earlier replay
   abandoned. R1 cannot zero a descriptor that replay never reached. R2
   retires it by epoch.
6. **Skipping fails at ring wrap (V1s, no fault).** Seq 3 at position 3
   is discarded because P1 did not persist. Replay moves the next position
   to 0. A new seq 3 at position 0 writes P1 and is discarded because its
   bitmap image did not persist. Replay moves the next position back to 3.
   The next replay finds the old seq 3 at position 3, whose chain names
   seq 2 and whose data now passes, and accepts it.
7. **Journal damage after acknowledgement (V2e shown, every variant).**
   Two-flush seq 4 is acknowledged, and a checkpoint loses power before its
   tail. Garbage hits seq 4's bitmap image, and replay discards seq 4. In
   another state, garbage hits the descriptor of acknowledged seq 3 while
   acknowledged seq 4 follows it. Replay stops at seq 2 and loses both.

### Answers

1. **Discarded history.** Yes, without any fault, under the specification
   before A1 and with the first flush alone (case 1). R1 removes the case
   without faults, but not after damage hides history behind a descriptor
   (case 5). R2 removed every resurrection in every run. Skipping fails at
   ring wrap (case 6).
2. **Partial installation.** Under V0 a kernel crash alone mixes homes
   (case 2), and the first flush removes that. With one fault, a checkpoint
   or replay interrupted after installing, followed by damage to the
   transaction, mixes homes in V1n, V1 and V1e (case 3). F1 removed every
   such state within these bounds. It refuses instead when a covered
   transaction is missing or its image fails.
3. **Chain conflicts.** None without a fault. With one fault they followed
   only damage to or loss of a descriptor (case 4). R2 removed them.
4. **Refusals.** The model's replay writes nothing when it refuses, by
   construction. A second classification of the same bytes always agreed.
   No variant refused without a fault.

Damage to the newest transaction's descriptor or image after
acknowledgement loses it, and damage to an earlier descriptor loses every
later transaction, in every variant ([Q6](format1.md#open-review-items)).
Damaged data of the newest data-check transaction loses it in every
variant, as the [data-check window](format1.md#data-check-commits)
documents. F1 turns part of the journal damage into refusals.

### Limits

- The bounds are small: one group, at most four commits, three crashes
  and one fault. A larger ring or longer history may reach cases these
  runs did not. The results are not a proof.
- The model leaves out what [Assumptions](#assumptions) excludes. Its
  checks are ideal, so it says nothing about the checksum algorithms,
  which the [vectors](format1-crc.md) cover.
- It does not measure the I/O cost of retirement or of F1's extra flush.
- An F2 variant was started, but its results were not validated. It is
  not published and is not evidence for or against F2.
- It tests rules, not code. META2b must still interrupt the real replay at
  every barrier, rerun these counterexamples as crash tests and check the
  refusal reports. META2a owns the codec vectors and META2c the FSCK
  checks ([verification plan](format1.md#verification-plan)).

### Provenance

The model is a temporary Python program, 589 lines, SHA-256
`b5f760ab9d15dd8dfb25b103415d35b594c368cf4ab3adc898c624300d9d6bb6`. It ran
under Python 3.13.18 on 2026-12-21 in scratch space outside the checkout.
It searches depth first and stores each visited state once. Two probes
of 23 and 36 lines import it unchanged and keep the first trace of a given
shape. One found the restart case 2 shape of counterexample 3 under V1n,
the other both Q6 cases of counterexample 7 under V2e. Both used A3's
bounds with garbage faults only.

## Decided rules, 2026-12-21

The owner chose R2 and F1 on 2026-12-21
([A1 decisions](format1.md#a1-decisions)), and the specification now gives
exact restart rules ([commit and selection](format1.md#commit-and-selection)).
A second program extends the model to those rules. The model above, its
runs and its results are unchanged. The extension also damages tail slots,
which the [assumptions](#assumptions) above exclude, so its tail results
lie outside the first model's fault boundary.

### Extension

The extension imports nothing from the first program. It copies it and
adds:

- **V3.** V2e with the rules as specified. Every tail write increments
  the publication count and alternates slots. The pair rules of
  [selecting a tail](format1.md#selecting-a-tail) apply. A descriptor from
  a later epoch refuses on its own. Recovery skips the floor record when
  the selected floor already covers the newest accepted transaction. Only
  the final recovery tail advances the epoch. The model's floor bound is
  `c < a <= c + R / 3`, because each of its transactions takes three ring
  positions.
- **V3x and V3y.** Counterfactuals that advance the epoch already at the
  recovery floor record. V3x applies the pair rules; V3y does not.
- **Tail faults.** An option that lets the one fault hit a tail slot:
  garbage, or a lost write that returns the slot to its previous durable
  content.
- **Gap evidence.** A record, without any action, of a valid current-epoch
  descriptor with the next sequence just past the position where the scan
  ended. Another record counts a current-epoch descriptor with a larger
  sequence than expected at the expected position.
- **Traces.** A separate program of 261 lines builds short restart traces
  from the model's transitions and checks the outcome of each.

### Runs

| Run | Bounds | Variant | States |
| --- | --- | --- | ---: |
| A3 | A3 above: ring and data faults | V3 | 13,156,098 |
| A3T | A3 with tail faults added | V3 | 16,497,476 |
| A3N | A3 without faults | V3x, V3y | 819,120 each |
| W3 | W3 above | V3 | 1,898,399 |
| B4 | B4 above | V3 | 9,320,560 |

**Without a fault.** V3 found no resurrection, mixed homes, chain conflict,
refusal or acknowledged loss in A3, W3 or B4. No run without a fault found
gap evidence or a larger sequence at an expected position.

**Advancing the epoch at the floor record.** Both counterfactuals refuse
57,360 states of A3N without any fault. In V3y every one is covered history
that the scan can no longer find, because the covered descriptors now carry
an earlier epoch than the tail. In V3x the pair rules catch 52,580 of them
first as a contradictory pair, and 4,780 refuse as missing covered history.
This is why a floor record keeps the epoch.

**With one ring or data fault (A3).** V3 found no resurrection, mixed
homes or chain conflict. The other findings, summed as garbage plus lost
write:

| Finding | Block hit | States |
| --- | --- | ---: |
| Acknowledged loss outside the window | descriptor | 73,888 + 117,120 |
| Acknowledged loss outside the window | image | 118,672 + 161,776 |
| Loss in the data-check window | data | 33,752 + 41,432 |
| Refusal: covered history missing | descriptor | 122,572 + 154,156 |
| Refusal: covered image failure | image | 196,808 + 235,832 |
| Refusal: image failure before a valid successor | image | 106,624 + 138,832 |
| Gap evidence | descriptor | 19,064 + 33,176 |

**With one tail fault (A3T).** The ring and data rows match A3 exactly.
The tail fault adds:

| Finding | Garbage | Lost write |
| --- | ---: | ---: |
| Resurrection | 128 | 128 |
| Mixed or wrong homes | 0 | 4,816 |
| Acknowledged loss | 0 | 4,816 |
| Larger sequence at an expected position | 0 | 2,472 |
| Gap evidence | 0 | 4,560 |
| Refusal: future epoch | 115,272 | 127,532 |
| Refusal: contradictory pair | 0 | 273,736 |
| Refusal: no valid tail | 31,575 | 2,600 |
| Refusal: covered history missing | 23,736 | 29,328 |
| Refusal: image failure before a valid successor | 10,048 | 13,760 |

In 540 states of each kind, recovery accepted a descriptor other than the
one first written for its sequence, carrying the same state. The model
does not count that as resurrection.

Garbage in a slot reads as a torn publication, so the older tail is
selected. That restores discarded history in 128 states, as a lost write
does. Mixed homes appeared only after a lost tail write. In the shortest
trace, recovery installs sequences 3 and 4 and loses power while its floor
record is written, which tears slot A. A lost write then reverts slot B
from `k = 3` to `k = 1`, so the only valid tail is two publications old
and claims sequence 1. The homes hold sequence 2, acknowledged sequences 2
to 4 are lost, and the expected position holds sequence 4, a larger
sequence than expected. The contradictory-pair refusals are lost writes
that revert the stale slot, so it no longer holds `k - 1`.

### Restart traces

The trace program reported 0 failed checks.

| Trace | Steps | Outcome |
| --- | --- | --- |
| T1 | A checkpoint's floor record for sequence 3 is durable; power fails before the homes | Recovery accepts and installs sequence 3 |
| T2, V3 | Recovery publishes its floor record, which keeps epoch 0; power fails before the homes | The next recovery installs sequence 3 |
| T2, V3y | As T2, with the floor record at epoch 1 | Refusal: covered sequence 3 missing, without any fault |
| T3 | Data-check sequence 3 loses P1; recovery discards it with nothing to install and publishes the final tail at epoch 1; a new sequence 3 writes P1 with the intended bytes; power fails before its descriptor persists | The old sequence 3 at epoch 0 ends the scan and stays retired. A repeated recovery classifies identically |
| T3, design test | One lost write reverts slot A from the final tail to its previous content | The epoch-0 tail is selected and the old sequence 3 is accepted again: resurrection |
| T3b | Sequence 3 acknowledged, then a power cut | Every block, including the three ring blocks of sequence 3, equals the design test's |
| T4 | Missing newest descriptor: a cut before the commit flush, and a lost write after the acknowledgement | Identical bytes. Acknowledged sequence 3 is lost |
| T4 | Missing newest bitmap image: the same two causes | Identical bytes. Acknowledged sequence 3 is lost |
| T4 | Missing middle descriptor: sequence 3's descriptor lost while sequence 4 follows | The scan stops at sequence 2. Sequence 4 past the gap is recorded as evidence. Sequences 3 and 4 are lost |
| T4 | Latest tail lost after reuse: a new sequence 3 at epoch 1 reuses the position, then a lost write reverts slot A | Refusal: future epoch |
| T5 | Every crash state of an installing recovery: 2 at the fence, 4 at the floor flush, 10 at the home flush, 4 at the final tail's flush | Each next recovery installs sequence 3, with no refusal, loss or mixed homes |

T3 and T3b are the [tail-fallback](format1.md#tail-fallback) design test.
The surviving bytes cannot show whether A was acknowledged. A sole older
tail cannot show that no newer tail existed. T4 gives the four
[Q6 cases](format1.md#journal-damage-after-acknowledgement).

### Limits of the extension

- The bounds are those of A3, W3 and B4 above. The results are not a
  proof.
- Tail faults hit the two slots only. Homes, several groups, hybrid images
  and real encodings stay excluded.
- Gap evidence is recorded, never acted on. The model does not evaluate a
  search past a gap or a second copy of anything.
- It counts no I/O and measures nothing.

### Provenance of the extension

The extension is a temporary Python program, 641 lines, SHA-256
`27adc601d2e595d6b180c43b9d861bfc188cf4f05ae83e3f3e1359d48bba3567`. The
trace program has SHA-256
`ae79e67019f31f4e510586a89ea090459da8d8c6820885116219762f46892be9`. Both
ran under Python 3.13.18 on 2026-12-21 in scratch space outside the
checkout. The first program was not modified; its SHA-256 still matches
the value above.
