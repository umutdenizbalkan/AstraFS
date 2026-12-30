# AFS-META2a · Provisional format 2 codecs

**Stage 1 of the [implementation plan](format1.md#implementation-plan),
provisional.** This page records the portable encoders and decoders for the
format 2 design candidate in [format1.md](format1.md). They were written to
test the proposed layout with real code before it freezes. The layout is
not frozen, and a later review may change it.

The codecs judge bytes that a caller supplies. They do not mount, replay,
commit, checkpoint, walk a tree, run FSCK, migrate or read a device. Nothing
here establishes crash safety, durability, authentication or production
readiness, and nothing here freezes the format. META1 and the overall META2
item stay open. This stage chooses no Q6 mechanism, adopts no G2 and
decides no Q7. It changes no Q8 constraint, guardrail or freeze criterion
([open review items](format1.md#open-review-items),
[decision paper](q6-q7-decision.md)). It follows three rules that the
owner confirmed on 2026-12-22 for these provisional codecs: S1, T1 and
META2a D1 ([confirmed rules](#confirmed-rules)).

## Scope

| In this stage | Not in this stage |
| --- | --- |
| Version-2 header, its features, both copies and the computed layout | `mkfs`, a default format or any mount path |
| The 64-byte envelope, its owner generation and the canonical checksum (C2 or C3) | Replay, commit, checkpoint and the two recovery phases (META2b) |
| Anchor, internal nodes, inode leaves and records, data forks, orphan, directory and extent leaves, inline mappings, bitmap and summary | Tree traversal, key ranges across nodes, link counts, reachability and ownership (META2c) |
| Journal 5 tail records, tail selection, descriptors, the successor classification, image checks C6 and C7, the kind-2 binding and data-check sets | FSCK, migration, hybrid enablement, performance and YARM |
| C1 to C8, the binding, XXH64 and SipHash-2-4 | Extended attributes and quotas: their tree magics refuse as unsupported (POSIX2) |

The existing formats, the probe, the CLI, the simulator and the Linux
platform are unchanged. A regression test shows that the existing probe
refuses a format 2 volume ([legacy path](#legacy-path)).

## Code

The codecs live in `astrafs-core` under a separate `format2` namespace.
They are `no_std`, allocate nothing, keep the crate's unsafe ban and add no
dependency.

| Path | Contents |
| --- | --- |
| [format2.rs](../core/src/format2.rs) | Namespace and the three check classes |
| [header.rs](../core/src/format2/header.rs), [layout.rs](../core/src/format2/layout.rs) | Header, features, copy classification and comparison; volume and group layout |
| [envelope.rs](../core/src/format2/envelope.rs) | Envelope, magic, coverage selection, `Context` and `Expect` |
| [anchor.rs](../core/src/format2/anchor.rs), [node.rs](../core/src/format2/node.rs) | Group anchor; internal nodes of every tree |
| [inode.rs](../core/src/format2/inode.rs) | Inode leaves, records, C4 and data forks |
| [orphan.rs](../core/src/format2/orphan.rs), [dir.rs](../core/src/format2/dir.rs) | Orphan leaves; directory leaves and entry keys |
| [mapping.rs](../core/src/format2/mapping.rs), [slotted.rs](../core/src/format2/slotted.rs) | Mapping items in extent leaves and inline; the binding and C8; the slotted leaf layout |
| [free.rs](../core/src/format2/free.rs) | Bitmap and summary blocks |
| [journal/tail.rs](../core/src/format2/journal/tail.rs) | Tail records, slot states, pair rules and tail selection |
| [journal/descriptor.rs](../core/src/format2/journal/descriptor.rs) | Descriptors, the expected-position classification and the data-check ring budget |
| [journal/image.rs](../core/src/format2/journal/image.rs) | C6 and C7 image checks, the kind-2 binding and data-check block sets |
| [xxh64.rs](../core/src/format2/xxh64.rs), [siphash.rs](../core/src/format2/siphash.rs) | XXH64 (specification 0.2.0, seed 0) and SipHash-2-4 |
| [error.rs](../core/src/format2/error.rs) | Typed errors |
| [checksum.rs](../core/src/checksum.rs) | Adds an incremental `Crc32c` beside the existing routine, for the C3 mask |

Tests are in [core/tests/format2](../core/tests/format2/main.rs). The
independent checker is [tools/format2_vectors.py](../tools/format2_vectors.py).
The fuzz targets are in [fuzz/fuzz_targets](../fuzz/fuzz_targets), with
shared builders in [fuzz/src/format2.rs](../fuzz/src/format2.rs).

## Checks and errors

Every structure separates three classes of check:

- **Local** checks need only the block: checksums, magic, zero rules, key
  order, item bounds and field ranges.
- **Context** checks need what the caller knows: the expected address,
  owner and generation, the group layout, the volume ID and the features.
  They take an explicit `Context` or `Expect`, never a default. A typed
  decoder also enforces its own rules, whatever the caller expects.
- **Deferred** checks need other blocks: parent key ranges, reachability,
  link counts, summary rebuilds and ownership. META2b and META2c own them,
  and no decoder reports them as verified.

**What a typed decoder enforces itself.** A caller's `Expect` can only
narrow these rules:

- Every leaf decoder accepts its own magic at level 0 only, and the internal
  node decoder accepts a level of at least 1. Encoders apply the same rule,
  because they decode what they wrote.
- Every tree block, root, leaf or internal node, lies in the group's dynamic
  area.
- A directory or extent block has an owner inode from 1 to the largest inode
  number and a nonzero owner generation. Every group structure has owner 0
  and owner generation 0. An owner expectation of the other kind never
  matches.
- A descriptor decodes only at a ring position of the group. `classify`
  uses the same check, and reports a wrong cursor as
  `Refusal::InvalidPosition` before it looks at the block, even a blank one.

Checked views have private fields with read-only accessors, and
`Tail::decode` returns a read-only `CheckedTail`. Body checks that assume a
checked envelope are internal to the crate. Direct decoding, journal image
validation and encoding therefore agree on every block
(`direct_and_image_checks_agree`).

`InlineItems::pack` is a packing helper, not a validating encoder. It
rejects items that do not fit and leaves the output zero. The enclosing
`InodeLeaf::encode` checks the items against the layout, as decoding does
(`packed_items_are_validated_by_the_leaf`).

An error names the structure, the block address when known, the record,
slot or entry index when there is one, the field, and the problem with its
expected and actual values. For example, the N9 conflict is
`ChainConflict { position: 7, sequence: 6, expected: 0x5c4ed587, stored:
0x78b72612 }`. A volume ID mismatch gives all 16 bytes of both IDs, so two
IDs that differ only in the second half stay distinguishable. Decoders check the envelope in the
[format's order](format1.md#block-envelope) and the body only after the
envelope passes. Every decoder is bounded: it reads only the blocks it is
given and loops at most over their slots, entries or bits.

Encoders are strict. Each writes the block, seals it and runs its own
decoder on the result, so it returns only bytes that its decoder accepts.
A refusal names the block's address and leaves the output all zero, so a
partial encoding never survives. Invalid bytes for tests are built by
helpers that patch a valid block and reseal it.

An accepted slotted leaf re-encodes to the same bytes: the slot table and
the dense payload layout are canonical, so a decoder accepts exactly one
byte layout for a set of items.

## Structures and tests

Test files are [header.rs](../core/tests/format2/header.rs) (H),
[blocks.rs](../core/tests/format2/blocks.rs) (B),
[journal.rs](../core/tests/format2/journal.rs) (J),
[rules.rs](../core/tests/format2/rules.rs) (R),
[decoders.rs](../core/tests/format2/decoders.rs) (D),
[fixtures.rs](../core/tests/format2/fixtures.rs) (F) and
[legacy.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/format2/legacy.rs) (L). Three tests in B cut
across structures. `single_bit_flips_are_refused` flips one bit in every
byte of each fixture and golden, and every bit of the masked record CRC
fields, and requires a refusal each time. `wrong_context_is_refused` decodes
valid blocks under another volume, another group and narrower features;
`envelope_checks_in_order` and `tree_envelopes_levels_counts_and_owners`
cover the address, owner and generation. `refused_encodings_leave_nothing_behind`
checks a refusal of each block encoder.

| Structure | Local and context checks covered | Tests | Fuzz target | Deferred, and to which stage |
| --- | --- | --- | --- | --- |
| Header, features, layout | Copies, rows, features, algorithm byte, recomputed layout; `J × N ≤ 65,536`, group minima, uneven groups, large geometries, overflow; unknown and reserved feature bits; device capacity | H: `golden_headers`, `layouts_recompute_every_boundary`, `layout_limits_and_minima`, `group_geometry_of_the_fixture_volume`, `feature_combinations`, `every_header_field_is_checked_in_order`, `device_capacity_and_encoder_refusals` | `format2_header` | Device reads and `mkfs` (META2b); the mount path (META2c) |
| Header copies | Blank, damaged, misplaced and contradictory valid copies, judged without device I/O | H: `blank_damaged_and_misplaced_copies`, `contradictory_valid_copies` | `format2_header` | FSCK's report of both copies ([META2c.5](format2-fsck.md)) |
| Envelope | Field order, magic, address, volume, group, level, flags, count, owner, generation, owner generation, reserved bytes; the type, level, tree placement and owner rules of each typed decoder | B: `envelope_checks_in_order`, `tree_envelopes_levels_counts_and_owners`, `coverage_is_selected_by_magic_and_level_only`; D: `a_leaf_decoder_takes_only_its_own_type`, `tree_blocks_lie_in_the_dynamic_area`, `owner_rules_hold_under_every_expectation`, `direct_and_image_checks_agree`, `a_volume_mismatch_shows_all_sixteen_bytes` | every block target | none |
| Anchor | Roots in the dynamic area, counts, reserve bounds, reserved bytes | B: `anchor_fields`, `goldens_decode_to_their_values` | `format2_anchor` | Next inode above every inode, exact counts, free count against summaries ([META2c.5](format2-fsck.md)) |
| Internal node | Capacity, key order, children in the dynamic area, parent range when the caller supplies it | B: `internal_node_capacity_and_body`; D: `root_expectations_still_bound_the_fan_out`; F: `n7_internal_node_is_not_masked` | `format2_node` | Child levels and keys inside each entry's range across nodes (META2c tree walk) |
| Inode leaf and records | C3 and C4 separately, slot zero rule, padding, number order, capacity, type table, field ranges, `blocks ≤ G` | B: `inode_records`, `inode_leaf_slots_order_and_capacity`; F: `n2_n3_n5_n6_n10_inode_leaf_coverage` | `format2_inode` | Link counts, directory sizes, parents, device numbers at use ([META2c.5](format2-fsck.md)) |
| Data forks and inline mappings | Inline items, tree roots, symlink bytes; exact capacity and one past it; inline digest offsets | B: `inline_items_capacity`, `golden_bytes_at_known_offsets`, `digests_in_leaves_verify_against_data`; D: `packed_items_are_validated_by_the_leaf` | `format2_inode` | Mapping query, merges, ownership against the bitmap (META2c) |
| Orphan leaf | Record kinds, cursor rules, order, capacity, zero rule | B: `orphan_records` | `format2_orphan_leaf` | Inode exists, link count and cursor agree ([META2c.4](format2-orphans.md#checks-between-records)) |
| Directory leaf | Dense disjoint slots, key order, keys below 2^62, inode, type, name length and bytes; key recomputation with the hash key as a separate check | B: `directory_entries`, `slotted_layout_is_dense` | `format2_dir_leaf` | Target type, link counts, reachability ([META2c.5](format2-fsck.md)) |
| Extent leaf | Item lengths, written and unwritten states, logical and physical ranges, allocation and data generations, order, exact capacity and one past it, the 459-block dense example, slotted digest offsets | B: `mapping_items_in_extent_leaves`, `slotted_layout_is_dense`, `golden_bytes_at_known_offsets`, `digests_in_leaves_verify_against_data` | `format2_extent_leaf` | Ownership, overlap across leaves, bitmap agreement ([META2c.5](format2-fsck.md)) |
| Binding and C8 | 64-byte binding, XXH64 seed 0, `LE64` at the payload-relative offset; a data-generation change alone keeps the binding; no binding for a block address that would overflow | F: `n11_codeword_controls_and_xxh64_digests`, `binding_fields_each_change_the_digest`; D: `a_binding_never_wraps_an_address`; J: `kind_two_binding_in_isolation` | `format2_extent_leaf`, `format2_inode` | Verification on read, `check --data` (INTEGRITY1) |
| Bitmap | Fixed bits of anchor, journal, bitmap and summary; bits past the group end; count 0 | B: `bitmap_and_summary_bodies` | `format2_bitmap` | Ownership against the trees ([META2c.5](format2-fsck.md)) |
| Summary | Entry bounds, the count from geometry and zero bytes after it (S1); comparison with a bitmap block of the same volume and group only when supplied | B: `bitmap_and_summary_bodies`; D: `summary_counts_follow_the_geometry`, `a_summary_compares_only_with_its_own_group` | `format2_bitmap` | Rebuild and report (META2b replay, [META2c.5](format2-fsck.md)) |
| Tail record and selection | Slot parity, floor bound up to `u64::MAX`, counters, reserved bytes; slot states; the three transitions; contradictory pairs; both copies of a publication and their agreement (2026-12-25); the clean flag against the floor, `c` and the transition (T1) | J: `epoch_and_floor_vectors`, `tail_slot_states`, `every_listed_pair_outcome`, `pair_rules_beyond_the_vectors`, `transition_predicate_over_the_five_tails`, `reachable_history_from_format`; R: `clean_flag_across_every_transition`, `a_clean_floor_never_exposes_the_other_slot`, `the_clean_flag_needs_a_completed_checkpoint`, `a_commit_after_a_clean_checkpoint_keeps_its_tail`, `install_floor_bound_up_to_the_largest_sequence`, `a_second_floor_at_the_largest_sequence_contradicts`, `slots_are_named_by_parity` | `format2_journal` | Repair of a lost copy ([2026-12-25](q6-q7-outcome.md)), freshness, publication order, the writer's proof for CLEAN (META2b) |
| Descriptor | Count, homes, addresses, generations, kinds, padding, parity, epoch, data-check fields, ring budget | J: `descriptor_bodies`, `data_check_ring_budget` | `format2_journal` | Writing descriptors and the commit orders (META2b) |
| Expected position | Invalid cursor, empty, incomplete, invalid body (META2a D1), retired, earlier lap, larger sequence, future epoch, chain conflict | J: `successors_after_each_pair`, `successor_classification_order`; R: `a_cursor_outside_the_ring_is_never_a_successor`, `a_sealed_descriptor_with_an_invalid_body_refuses`; F: `n9_wrong_predecessor_is_a_typed_chain_conflict` | `format2_journal` | The scan, the decision table and installation (META2b); gap evidence ([2026-12-25](q6-q7-outcome.md)); raw hybrid images at the cursor |
| Images, C6 and C7 | Recomputed, stored and entry values all equal; type checks of each image; the raw final byte | B: `journal_image_bodies_use_their_type_checks`; J: `hybrid_images_with_data_check`; F: `n1_substituted_image`, `n4_n4b_trailer_and_body_damage`, `n8_raw_data_image_final_byte`, `generation_two_pair_and_isolated_mismatch` | `format2_journal` | Judging failures by coverage and successor (META2b) |
| Kind-2 binding | Every image first, then the binding; missing images as failures; a failed C8 before any contradiction, in every entry order; a complete set that contradicts its binding as a contradiction; C7 alone never binds | J: `kind_two_binding_in_isolation`, `hybrid_images_with_data_check`; R: `image_failure_outranks_a_contradiction_in_both_orders`, `the_entry_order_never_changes_the_class` | `format2_journal` | Hybrid enablement (disabled, [requirement](format1.md#raw-hybrid-images-at-the-expected-cursor)) |
| Data-check set | Block list, duplicates, generation and digest checks | J: `data_check_block_sets`, `data_check_ring_budget` | `format2_journal` | Reading the data blocks during replay (META2b) |

## Checksums

| Row | Implementation | Evidence |
| --- | --- | --- |
| C1 | `VolumeHeader::decode` over `[0, 4092)` | `golden_headers`, the header goldens |
| C2, C3 | `envelope::coverage` selects the row from the magic and level only. C3 masks the 15 record CRC fields `[316 + 256i, 320 + 256i)` | `coverage_is_selected_by_magic_and_level_only`, N7, N10 |
| C4 | Checked separately on each live record, after C3 | N3, N5 |
| C5 | `Expected.chain` carries the verified predecessor's checksum; the tail's chain for the first descriptor | N9, `reachable_history_from_format` |
| C6 | Recomputed, stored and entry values must all be equal | N1, N4, N4b |
| C7 | CRC32C of the full raw 4,096-byte block | N8 |
| C8 | `XXH64(binding ‖ block)`, seed 0, over 4,160 bytes, stored `LE64` at `[32 + 8j, 40 + 8j)` of the payload; required for kind 2 | N11, `binding_fields_each_change_the_digest`, `kind_two_binding_in_isolation` |

The core's [XXH64](../core/src/format2/xxh64.rs) is written in safe Rust,
needs no `std` and uses a fixed 32-byte buffer, as INTEGRITY1's code
constraints require. [INTEGRITY1](integrity1.md#xxh64) measured it and kept it.

## Evidence

### Published fixtures

The fixtures in [format1-crc.md](format1-crc.md) are rebuilt through the
real encoders: the 14 hashed blocks of [fixtures](format1-crc.md#fixtures)
and the 9 new blocks of the
[epoch and install floor vectors](format1-crc.md#epoch-and-install-floor-vectors).
`fixtures_match_published_checksums_hashes_and_bytes` (F) and
`epoch_and_floor_vectors` (J) compare each block's SHA-256 and checksum, and
the stored bytes the page lists, with the published values. The tests hold
those values as constants copied from the page, never derived from the
codecs. `fixture_decoders_accept_every_fixture` decodes each fixture.

| Case | Test | Result through the codecs |
| --- | --- | --- |
| N1 substituted image | `n1_substituted_image` | Image failure: recomputed `0x84ebc478`, entry `0x2bc2aa2e` |
| N2 changed record | `n2_n3_n5_n6_n10_inode_leaf_coverage` | C3 mismatch: `0x14d5f139` against stored `0xcd54cfcd` |
| N3 record CRC alone | same | C3 passes; C4 of record 0: expected `0x5073f0c7`, stored `0x5073f0c6` |
| N4 trailer alone | `n4_n4b_trailer_and_body_damage` | Image failure: stored `0x2bc2aa2f` differs from recomputed and entry |
| N4b body, intact trailer | same | Image failure: recomputed `0xbe428ed1` differs from stored and entry |
| N5 last live slot | `n2_n3_n5_n6_n10_inode_leaf_coverage` | C3 mismatch: `0x22a75a49` against `0x3c05f519` |
| N6 nonzero unused slot | same | C3 passes; zero rule at offset 572 |
| N6b nonzero padding | same | C3 mismatch (`0xfc9d89c5`); the zero rule also refuses after a reseal |
| N7 internal node | `n7_internal_node_is_not_masked` | C2 mismatch: `0xb31417ca` against `0x283f3909` |
| N8 raw data, final byte | `n8_raw_data_image_final_byte` | C7 `0x40ebe512` against entry `0xed96b643` |
| N9 wrong predecessor | `n9_wrong_predecessor_is_a_typed_chain_conflict` | `ChainConflict` at position 7, sequence 6, expected `0x5c4ed587`, stored `0x78b72612` |
| N10 leaf sealed with C2 | `n2_n3_n5_n6_n10_inode_leaf_coverage` | C3 mismatch: `0x8ae87ebb` stored, `0xcd54cfcd` expected |
| N11 codeword-shaped data | `n11_codeword_controls_and_xxh64_digests` | Both CRC32C controls collide as published; the XXH64 digests differ and match the published values |

`generation_two_pair_and_isolated_mismatch` checks the valid generation-2
pair and keeps the isolated first-after-format descriptor as a mismatch.

### Pair outcomes

`every_listed_pair_outcome` runs each row of the
[required outcomes](format1-crc.md#epoch-and-install-floor-vectors) through
`select_tail`, and `successors_after_each_pair` runs the ring rows through
`classify`:

| Slots and ring | Codec outcome |
| --- | --- |
| Tail and floor tail | `Pair`, `FloorRecord`; the successor at epoch 0 is `Valid` |
| Floor tail and checkpoint tail | `Pair`, `Completion { final_recovery: false }` |
| Floor tail and recovery tail | `Pair`, `Completion { final_recovery: true }` |
| Tail and discard tail | `Pair`, `RecoveryWithoutInstallation`; the successor at epoch 0 ends as `Retired` |
| Discard tail and the successor at epoch 1 | `Valid` |
| Tail and the successor at epoch 1 | `FutureEpoch` refusal |
| Tail and the floor tail at epoch 1 | `Contradictory`, field epoch |
| Floor tail and the checkpoint tail below the floor | `Contradictory`, field checkpoint sequence |
| Discard tail in B and recovery tail in A | `Contradictory`: two zero floors with `c` advancing at an unchanged epoch |
| Floor equal to `c`, or past the bound | `Invalid` slot, field install floor; `Sole` with the existing tail |

A `Pair` is consistent and nothing more: it carries no freshness
guarantee. `Sole` reports a selected publication without a valid
predecessor. Since [2026-12-25](q6-q7-outcome.md) each publication has two
copies, and recovery restores a lost one before it goes on.

### Arithmetic fixtures and reachable history

The published tail vectors are isolated arithmetic: the existing tail has
`k` 2 and `c` 5, which a volume cannot reach from format.
`reachable_history_from_format` instead builds a history that the protocol
can produce: format (`k` 1, `c` 1), the first writable open with a final
recovery tail at epoch 1, commit 2 at `s + 3` with two images, a floor
record and a checkpoint tail, then commit 3 and a recovery that installs it
with a new epoch. Each publication passes `select_tail` with the expected
transition, and each descriptor passes `classify` at its expected position.
Each transaction logs an anchor and a bitmap at its own generation, and its
image set passes `check_images` before the test builds the tails that install
it. A separate transaction 3 that logs the images of transaction 2 passes C6
and refuses at the envelope generation, expected 3 and actual 2.
The test stops at the codec boundary: it is a codec-consistent sequence, and
does not show that replay or recovery produce it. META2b must produce such histories from
its own commit and recovery code and run them through these codecs.

### Independent checker

[tools/format2_vectors.py](../tools/format2_vectors.py) is a Python program
outside the Rust dependency graph, with its own bitwise CRC32C, XXH64 from
specification 0.2.0, SipHash-2-4 and SHA-256 from `hashlib`. It builds 35
blocks: the 23 published fixtures, the N9 successor and 11 goldens for
structures without fixtures. It checks the published hashes and checksums,
then, with `--compare DIR`, requires every block the Rust tests write to
`DIR` (`ASTRAFS_FORMAT2_DUMP=DIR`) to match its own bytes exactly and every
block to have been written. CI runs both.

The checker also builds 36 further cases, kept apart from the 35 blocks and
compared the same way: summary blocks at each boundary of `M`, a floor with
CLEAN set, floors near `2^64 - 1`, a descriptor and an inode leaf outside
their areas, empty orphan and extent leaves for the type checks, the kind-2
sets of the precedence tests, tails at `c = 1` with CLEAN clear and set, and
the images, descriptors and recovery tail of the history from format. It derives each value itself, including
the values that the review of these codecs reported: `0x9e11e26b` and `0x434ffad8`
for the floor pair, `0x794911aa` for position 1027, and `0x6be2ad1e` and
`0x0eacf9bc` for the descriptors of the kind-2 sets. The inode leaf of the
kind-2 set with the bad digest has the C3 value `0xd418fb8f`. The later cases match
these reported C2 values:

| Case | C2 |
| --- | --- |
| B, `k` 1, `c` 1, epoch 0, CLEAN clear and set | `0x7453698c`, `0xac62776b` |
| A, `k` 2, `c` 1, epoch 1, CLEAN clear and set | `0x19835d27`, `0xc1b243c0` |
| Anchor, bitmap and descriptor of transaction 2 | `0x9d43340d`, `0xd5df1aef`, `0xb33121e2` |
| Anchor, bitmap and descriptor of transaction 3 | `0xb99c0996`, `0xf1002774`, `0x77b5db49` |
| Descriptor of transaction 3 with the images of transaction 2 | `0xd7801c4d` |
| Recovery tail A, `k` 6, `c` 3, epoch 2 | `0xe70175a3` |

SHA-256 of the goldens, pinned in the checker and the tests:

| Golden | Structure | SHA-256 |
| --- | --- | --- |
| `header_copy0` | Header copy 0, fixture volume | `cf23dd13efeeddb753c3aafa98b8c18da8e6a894d54c5f0eda0615b2ac8e6f35` |
| `header_copy1` | Header copy 1 | `607583220da60500dab67e10bcfd236f24c0f639e11742c9c56ec0f90696d6c0` |
| `header_uneven` | Header with uneven groups | `d795533106e27050409c2274e4dc0c481612af98cfde76399ef5923a29c4d517` |
| `anchor` | Group anchor | `e50a7128c23f7f110a5fb9ac6344f2d5d107735e28ad1f5ab616aef52ec998b6` |
| `orphan_leaf` | Orphan leaf | `5ad53a09483e7dd7932e4e7572a529b5f19900e8b271cc199086f7c85147cca0` |
| `dir_leaf` | Directory leaf | `4f1ffc9a37a9a1adee6e14ac821abd739bef73dbd7a3db81d1c3eaa1486a908a` |
| `extent_leaf_dense` | The 459-block dense extent leaf | `c9913db23c39ff56d39f5e4905164c60d3f03424e4dae564d6a0ad3ab2269b1b` |
| `summary` | Free summary | `3a8c59c565b8a65a419ac2ed2714849d3dee3fd1821c216bb8937a555108b100` |
| `inode_leaf_mixed` | Inode leaf with inline, tree and symlink forks | `7c3c8c7cadd9b1396a07288c4df915f66706a4d2ce82b85d230176bb0ef9dbc7` |
| `inode_leaf_image` | Inode leaf logged by a data-check transaction | `03d802e582872d95992057d6eff2122ed52c415df373c0be5c524fe5b99d1358` |
| `descriptor_data_check` | Descriptor with data-check fields | `31e9ec4a39135fa988b7fbc108f8f3a38e737380c9f294956673ad5506969ddf` |

`golden_bytes_at_known_offsets` checks selected fields byte by byte against
values written out in the test. `goldens_decode_to_their_values` decodes
each golden back to the values it was built from.

### Malformed input

Beyond the negative cases, the tests cover boundary values on each side of
the ranges they check, wrong contexts (another address, group, owner,
generation, volume or feature set), single-bit flips in every fixture and
golden, and structural errors resealed so that the checksum passes and the
structural check must refuse. Encoders refuse the same values, and
`refused_encodings_leave_nothing_behind` checks that each refusal names the
block and leaves the output all zero.

## Confirmed rules

A review of these codecs recommended a rule for each reading that the format
left open. The codecs, tests, checker and fuzz models follow them. The owner
confirmed all three on 2026-12-22 ([record](format1.md#open-review-items)).
The rules are approved, and the format and these codecs stay provisional.
[format1.md](format1.md) states the same rules in full. No published vector
or golden changes.

**S1, the envelope count of a summary block**
([format rule](format1.md#free-space)). The count is the exact number of
bitmap blocks that the summary block covers. For a valid zero-based index
`j`, it is `min(1,007, M − 1,007 × j)`. The index is checked before the
subtraction, and every unused byte is zero. The bitmap envelope keeps count
0. `summary_counts_follow_the_geometry` uses an explicit table for `M` = 1,
1,006, 1,007, 1,008, 2,014 and 2,015. It includes the last partial block, an
index past the end, a wrong count and a nonzero unused byte under a valid
checksum. The fixture group has `M = 1`, so the existing one-entry golden
stays.

**T1, the clean flag** ([format rule](format1.md#the-clean-flag)). CLEAN
asserts that the summaries and the anchor's free count are durable and exact
for the state installed through `c`. A clear bit gives no assurance. Neither
value establishes freshness, an empty ring, a clean shutdown or permission to
skip recovery.

- The bit starts clear at format. Every floor record, including a raised
  floor, and every final recovery tail has it clear, from either value
  before.
- A checkpoint tail that completes an installation at the same epoch may
  carry 0 or 1. A writer may set 1 only after the exact values for `c` are
  durable. The codec checks this structure only. The proof belongs to META2b.
- No transition changes the flag alone, and the rule adds no publication and
  no flush. All other flag bits stay reserved. The rules for `k`, the epoch,
  the chain and the floor do not change.
- CLEAN set implies floor 0 and `c > 1`, because the completion that sets it
  has `c = a` above an older `c >= 1`. A sealed, otherwise valid tail that
  breaks this is a contradiction. `classify_slot` reports
  `SlotState::CleanContradiction` with the reason, `ActiveFloor` or
  `NoCheckpoint`, and an error on the tail flags at the slot's address.
  `select_tail` returns `TailSelection::CleanContradiction` whatever the other
  slot holds and whichever is newer, so the slot is never treated as missing.
  The encoder refuses the same fields.

`clean_flag_across_every_transition` tests both bits on both sides of each
transition in both slot orders.
`a_clean_floor_never_exposes_the_other_slot` and
`the_clean_flag_needs_a_completed_checkpoint` cover both reasons in both
slots, with a sole slot, a damaged peer and a legal successor, and
`a_commit_after_a_clean_checkpoint_keeps_its_tail` shows that a commit leaves
the flag and its meaning alone.

**META2a D1, a sealed descriptor with an invalid body**
([format rule](format1.md#sealed-descriptor-with-an-invalid-body)). In a
metadata-only journal, a block at a valid ring position that passes C2 and
the whole descriptor envelope and then fails a body check refuses the group.
`classify` returns `Refusal::InvalidBody` with the position and the
underlying error, which keeps the field and the entry index when there is
one. It gives no valid successor, no permission to discard or install, and
no authority to scan past the block. The caller must write and flush nothing.
The refusal is separate from a chain conflict, a future epoch, an incomplete
end and an I/O error. `a_sealed_descriptor_with_an_invalid_body_refuses`
reseals kind 7, duplicate and prohibited homes, invalid flags and data
counts, and nonzero reserved bytes. A zero block, a failed C2 and a failed
envelope still end the ring, subject to the covered-gap rule, and a valid
descriptor of an earlier epoch still retires.

This rule is unrelated to [D1 on inode storage](format1.md#d1-inode-storage).
It assumes that a torn descriptor is recognizable, because it fails C2 except
for a chance match. A matching CRC alone cannot prove where the bytes came
from. The rule has no authority over raw hybrid data at a cursor, and hybrid
stays disabled.

**Precedence for kind-2 sets.** This is not a new rule. Step 1 checks every
image. Then C8 is checked for every kind-2 image with exactly one item, and
the first structural contradiction is kept meanwhile. A failed C8 is an image
failure and is reported before any missing or duplicate binding. An image
without exactly one item is never reported as verified. The
[order of evaluation](format1.md#descriptor) and the
[decision table](format1.md#decision-for-a-transaction) already put a failed
C8 in the image-failure row, above the row for a set whose images all pass,
so no conflict with the specification was found.

### Limits of the clean flag

The local condition is necessary, not sufficient. At `c > 1` with floor 0 and
no valid predecessor, `select_tail` returns `Sole` for a tail with CLEAN set:
the bytes do not show whether a completion or a final recovery wrote it. The
rule for final recovery tails is checked only against the stale slot. The
codec certifies neither the writer nor the durable summaries.

Other interpretations, none of which changes a published vector:

- `AFS2XATT` and `AFS2QUOT` refuse as unsupported until POSIX2; the quota
  feature is an unsupported read-only compatible bit.
- A symlink target up to 112 bytes is stored inline, a longer one in
  extents. A tree fork uses 16 bytes.
- The anchor's bounds are derived from the group layout. A non-root leaf
  must not be empty.
- A data-check block list accepts an identical duplicate once and refuses
  differing duplicates.
- The per-group minimum is checked defensively, though the header rules
  already imply it.
- Kind-2 handling at the expected cursor is open, and hybrid images stay
  disabled. The classification assumes a metadata-only journal, and its typed
  refusals apply only to genuine descriptors.

## Fuzzing

Nine targets are registered in the separate fuzz workspace:
`format2_header`, `format2_anchor`, `format2_node`, `format2_inode`,
`format2_dir_leaf`, `format2_extent_leaf`, `format2_orphan_leaf`,
`format2_bitmap` and `format2_journal`. Each target feeds its decoder three
inputs per run:

1. the arbitrary input as read;
2. the same input resealed with the canonical checksum, so that the
   structural checks run. When the coverage matches, a refusal must come
   from past the checksum;
3. a valid block built by the encoders from fields the input chooses, in
   one of six contexts (two geometries, each with no integrity, digests,
   or digests and data check), then mutated by one to eight edits, with or
   without a reseal.

Every target checks the round trip: an accepted block re-encodes to the
same bytes, a refusal names the expected address, and a refused encoding
leaves its output all zero. Each target also checks its own properties:

| Target | Extra properties |
| --- | --- |
| `format2_header` | `select_copies` agrees with `classify_copy` on both copies; the layout tiles the device; capacity and group lookup |
| `format2_anchor`, `format2_orphan_leaf` | The seed decodes to the values it was built from |
| every tree target | The decoder refuses every other tree type or level; tree placement and owner rules hold under every expectation |
| `format2_node` | `check_range` against a parent range |
| `format2_inode` | Inline digest offsets lie within the fork; a record with C4 restored is canonical |
| `format2_dir_leaf` | `check_keys` with the volume's hash key |
| `format2_extent_leaf` | C8 verifies; a one-bit data flip or another inode refuses; a data-generation change keeps the binding |
| `format2_bitmap` | Free and longest-run counts against an independent count; a cleared fixed bit names its index; the summary count from geometry; `Summary::compare`, also with a bitmap of another volume |
| `format2_journal` | Tail selection against a model that reads the raw bytes and uses 128-bit arithmetic, with sequences near `u64::MAX`, both clean bits, clean contradictions of both kinds and every transition with one field off; `classify` against an independent body model, with cursors outside the ring; the ring budget; complete and incomplete image sets in shuffled entry order, with missing images as failures, a data flip as a failure of its entry, and a stray kind-2 image as a contradiction |

CI runs every existing target and the nine new ones with unchanged flags:
`-runs=4096 -max_len=4097 -len_control=0 -seed=13 -timeout=10
-rss_limit_mb=1024`. Locally, on the final code from an empty corpus with
those flags, all 15 targets passed. Run four at a time, they took 71 seconds
without builds, and the nine new ones between 2 and 42 seconds each. The
fuzz job's limit is 15 minutes. On the revision before the owner's
confirmation, a further 60 seconds at seed 29 ran 7,988
to 126,851 inputs in each of the other eight new targets without a failure.

In that longer run the journal target stopped on a fault of its own: its
input builder added 1 to a next position of `u64::MAX`. The codec was not
involved. The builder now wraps, the crashing input passes, and 120 seconds
at each of the seeds 29, 31 and 37 ran 62,300 inputs without a failure. With the condition on CLEAN at `c = 1`
added, 120 seconds at each of the seeds 29 and 31 ran 24,079 inputs without a
failure.

The extent-leaf target found one encoder defect during development: a
refusal detected late in a slotted or inline encoding left a partial
encoding in the output. `slotted::write` and `InlineItems::pack` now zero
the output on every error, and `refused_encodings_leave_nothing_behind`
covers each encoder. The crashing input replays cleanly after the fix. The
same review found that refusals of the caller's input, such as too many
records, named no block address; they now name it.

The [fuzz table in format1.md](format1.md#untrusted-images) also lists
`format2_tree_walk` and `format2_xattr`, and at the time `format2_migrate`, since [cancelled](format1.md#o6-legacy-cutover). They need tree
traversal (META2c), attributes (POSIX2) and migration, which belong to
later stages, and are not part of META2a.

## Legacy path

**Until 2026-12-30.** The older probe [left the source](kcore1.md#kcore1c1-format-2-alone). Now
[versions.rs](../core/tests/format2/versions.rs) checks the other direction: this code refuses every other version, also beside a good copy.

`legacy_probe_and_discover_refuse_version_2` writes two valid version-2
header copies and checks that the existing `probe`, `discover` and
`Header::decode` refuse them as an unsupported version 2. The probe reads
blocks 0 and 1 only. No default, CLI option or mount path reaches the
format 2 codecs.

## What META2b and META2c still need

- **META2b** (done in the simulator, see [its record](format2-journal.md)): format-2 `mkfs`; writing descriptors, images and tails in
  both commit orders; the scan, the decision table and installation; the
  two recovery phases with the epoch and the floor; reading data-check
  blocks and verifying them with C8; the crash matrix; histories produced
  by real commit and recovery code and checked through these codecs; the
  writer's proof that the summaries and the anchor are durable and exact
  before it sets CLEAN.
- **META2c.1** (done in the simulator, see [its record](format2-trees.md)):
  tree loading and traversal with child levels and key ranges, block
  allocation, and the `format2_tree_walk` fuzz target.
- **META2c.2** (done in the simulator, see [its record](format2-namespace.md)):
  link counts, directory sizes and parents kept by real operations, and the
  checks between trees on their way.
- **META2c.3** (done in the simulator, see [its record](format2-mappings.md)):
  file contents, digests written and checked by real operations, changes of
  the mapping's form, and the mapping query.
- **META2c.4** (done in the simulator, see [its record](format2-orphans.md)): the orphan
  tree, its rules against inodes and mappings, and reclamation.
- **META2c.5** (done, see [its record](format2-fsck.md)): FSCK for format 2 with a full
  check of the same rules and of reachability, ownership of every block against the
  bitmap, and the rebuild of summaries.
- **META2c.6** (done in the simulator, see [its record](format2-crash.md)): the crash
  matrix, faults and costs with real operations.
- **META2c.7** (in progress): [symlink creation](format2-namespace.md#symlinks), done, then
  a mount.
- **Outside META2:** hybrid
  enablement and the freeze. [INTEGRITY1](integrity1.md) measured XXH64, and [METAPERF1](metaperf1.md#crc32c) CRC32C.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Pass |
| `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, with the CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked` | Pass: 327 passed, 0 failed, 35 ignored, including all 77 format 2 tests |
| `cargo test --release -p astrafs-core --test format2` | Pass: 77 passed, 0 failed |
| `cargo doc` with `-D warnings`, `cargo check -p astrafs-core --no-default-features` | Pass |
| No-OS builds for `x86_64-unknown-none`, `aarch64-unknown-none`, `riscv64gc-unknown-none-elf` | Pass |
| CI steps run from the workflow: headers and licenses, unsafe policy and core dependencies, fstests harness, guide doctests | Pass |
| Independent checker against 71 dumped blocks (35 blocks and 36 further cases), as the CI step runs it | Pass |
| Fuzz workspace `fmt` and Clippy 1.100.0 | Pass |
| 15 fuzz targets with the CI flags, and longer runs of the nine new ones | Pass, after one fix to the journal target ([fuzzing](#fuzzing)) |
| Links and anchors in `doc/`, `git diff --check` | Pass |

Local limitations: the 35 ignored tests are the existing ones that need
`/dev/fuse` or run only in release CI, as on main. The mounted, PERF and
READ1 jobs were not run locally; this change does not touch their code.
The fuzz runs used a local nightly toolchain with `cargo-fuzz` 0.13.2. CI
repeats these checks except the longer fuzz runs, the link check and
`git diff --check`.
