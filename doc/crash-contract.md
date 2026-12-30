# Restart and acknowledgement contract

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.
> For format 2 see the [crash qualification](format2-crash.md).

AstraFS can test a candidate commit policy by predicting the allowed restart
view **before** decoding the crashed image. The [executable test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/images/barriers.rs)
uses one clean v3 image, a four-block mapped overwrite and its explicit
sync. It compares an ordinary write with a single opt-in group of four
non-overlapping writes. Each case starts from the same checkpoint.

## What can survive

Let O be the old logical file and N the file after the whole transaction.
Define three usable restart states for this fixture.

- **Old** selects the prior checkpoint. Ignore uncommitted log bytes. The
  complete file must equal O.
- **Redo** selects a complete, validated commit one sequence ahead. The
  committed log takes precedence over homes, even when installation
  stopped halfway. Read-only check reports pending replay. Successful
  recovery must yield N.
- **Installed** selects the new checkpoint with all homes durable. The
  complete file must equal N without needing the log for reconstruction.

The journal assumes ordered writes, honest successful flushes and
[recognizable prefix tears](journal.md#verification-and-limits). Under
those assumptions the restart view must be usable. **Refuse** is separate.
Contradictory tags outside that model must stop check and writable reopen
without guessing or changing the image. This preserves evidence and can
leave acknowledged data inaccessible. It does not satisfy availability.

| Barrier | None of this barrier's pending writes persist | All persist, even if the reply is lost | Interrupted persistence in this fixture |
| --- | --- | --- | --- |
| Reopen fence on the clean seed | Old | Old | Old |
| Log payloads | Old | Old | Old |
| Publish commit descriptor | Old | Redo | New first tag only selects Old. New last tag only requires refusal. |
| Install homes | Redo | Redo | Redo overrides any mixture |
| Checkpoint | Redo | Installed | New first tag only selects Redo. New last tag only requires refusal. |
| Caller sync after drain | Installed | Installed | Installed |

The fence is a setup cost on reopening. The five subsequent rows are
the [PERF2 barriers](perf2.md#five-barriers). A failed operation alone
cannot tell the caller which column applies. In particular a new durable
commit can precede the return from publish. The caller sync can surface
a delayed backing error even after checkpoint. Preserve the error.
The [Linux image](../platform/linux/src/image.rs) retries an interrupted
system call and stops the shared writer on other sync errors. Repeating
a failed sync cannot certify which bytes survived.

## Who was told what

- An ordinary write in this test returns after checkpoint. Its later
  explicit sync is a separate result.
- The experimental publisher may acknowledge the group after publication.
  Until drain completes it retains exclusive access. Every acknowledged
  group must yield N after recovery within the prefix model. A later
  drain error cannot revoke that acknowledgement or authorize reuse.
- The [PERF3 queue](perf3.md#queue-contract) may cancel or expire members
  only before sealing. Cancelled requests contribute no change. Sealed
  members share publication and a separate drain outcome. A sync request
  runs alone, follows previous drains and completes after its own caller
  barrier. Later admissions cannot cross it. An uncertain publication,
  drain or sync error stops service. Distinguish unsubmitted requests
  from requests that may already be durable.

## Regression gate

At each of six flushes inject an I/O error and a power cut on both sides
of the effect, then two alternating 512-byte sector masks (`0x55`, `0xaa`)
over pending blocks. Only the first and last control sectors change in
this fixture. Reopen from durable bytes alone. Compare the legacy and
primary checks with [Linux status translation](management.md#the-linux-helpers),
verify byte identity across all three, then try writable reopen twice.
Check every file byte on success and recheck the image. For contradictory
controls require the specific conflict twice and unchanged bytes.

Each path has one successful control plus 36 interruptions. The predicted
counts per path are 15 Old, 11 Redo, 8 Installed and 2 Refuse. Both
refusals use the reverse tag pattern, one at publication and one at
checkpoint. The latter exercises a **post-acknowledgement** refusal for
grouped writes. No valid read may return a mixture or a partial group.

```sh
cargo test --locked -p astrafs-linux --features commit-experiments --test images barriers::
```

Keep the [write-prefix and replay tests](perf2.md#controlled-experiments),
[queue faults](perf3.md#crash-and-concurrency-checks) and
[sector tests](hardening.md#interrupted-flushes) alongside this check.
This is bounded regression evidence. It cannot cover arbitrary corruption,
broken flush promises, other outstanding writes, real power failure or
all queue interleavings. Checkpointed file data lack general integrity
coverage. The file comparison here supplies an independent expected value.

## Applying the research

[PoWER](https://people.csail.mit.edu/nickolai/papers/leblanc-power.pdf)
motivates checking possible crash states at each durable update.
[Perennial](https://pdos.csail.mit.edu/papers/perennial%3Asosp19.pdf)
also addresses concurrent operation and repeated recovery. This test
borrows those questions without claiming a mechanized proof. The
[FITO preprint](https://arxiv.org/abs/2603.01384) motivates separating
visibility from persistence. [Empirical work on failed fsync](https://www.usenix.org/conference/atc20/presentation/rebello)
reinforces the need to preserve uncertainty after failure.

[PERF4](perf4.md#restart-and-cancellation-checks) changes when the
experimental queue groups requests. Its simulator tests predict the
restart and both notifications across each legal prefix size. Mounted
sync, the tree and the disk format remain unchanged.
[CONC3](conc3.md#verification) repeats the same restart checks under
ordered admission and exercises shutdown during an install barrier.
A different index or a second logging tier needs separate evidence on
larger workloads.

[Meld](https://www.microsoft.com/en-us/research/publication/optimistic-concurrency-control-by-melding-trees/)
suggests a later experiment with intentions. A batch of disjoint mapped
overwrites alone establishes no general conflict rule. First specify the
snapshot version, validate read and write sets including inode identity,
mapping reuse and namespace aliases, and test conflicts against a serial
reference. Before relaxing device-wide sync, account for shared failure,
dependency order and safe log reuse across groups.
