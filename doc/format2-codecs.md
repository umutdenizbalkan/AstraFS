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
[decision paper](q6-q7-decision.md)). Three readings of the format need an
owner decision ([open questions](#open-questions)).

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
  They take an explicit `Context` or `Expect`, never a default.
- **Deferred** checks need other blocks: parent key ranges, reachability,
  link counts, summary rebuilds and ownership. META2b and META2c own them,
  and no decoder reports them as verified.

An error names the structure, the block address when known, the record,
slot or entry index when there is one, the field, and the problem with its
expected and actual values. For example, the N9 conflict is
`ChainConflict { position: 7, sequence: 6, expected: 0x5c4ed587, stored:
0x78b72612 }`. Decoders check the envelope in the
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
[fixtures.rs](../core/tests/format2/fixtures.rs) (F) and
[legacy.rs](../core/tests/format2/legacy.rs) (L). Three tests in B cut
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
| Header copies | Blank, damaged, misplaced and contradictory valid copies, judged without device I/O | H: `blank_damaged_and_misplaced_copies`, `contradictory_valid_copies` | `format2_header` | FSCK's report of both copies (META2c) |
| Envelope | Field order, magic, address, volume, group, level, flags, count, owner, generation, owner generation, reserved bytes | B: `envelope_checks_in_order`, `tree_envelopes_levels_counts_and_owners`, `coverage_is_selected_by_magic_and_level_only` | every block target | none |
| Anchor | Roots in the dynamic area, counts, reserve bounds, reserved bytes | B: `anchor_fields`, `goldens_decode_to_their_values` | `format2_anchor` | Next inode above every inode, exact counts, free count against summaries (META2c) |
| Internal node | Capacity, key order, children in the dynamic area, parent range when the caller supplies it | B: `internal_node_capacity_and_body`; F: `n7_internal_node_is_not_masked` | `format2_node` | Child levels and keys inside each entry's range across nodes (META2c tree walk) |
| Inode leaf and records | C3 and C4 separately, slot zero rule, padding, number order, capacity, type table, field ranges, `blocks ≤ G` | B: `inode_records`, `inode_leaf_slots_order_and_capacity`; F: `n2_n3_n5_n6_n10_inode_leaf_coverage` | `format2_inode` | Link counts, directory sizes, parents, device numbers at use (META2c) |
| Data forks and inline mappings | Inline items, tree roots, symlink bytes; exact capacity and one past it; inline digest offsets | B: `inline_items_capacity`, `golden_bytes_at_known_offsets`, `digests_in_leaves_verify_against_data` | `format2_inode` | Mapping query, merges, ownership against the bitmap (META2c) |
| Orphan leaf | Record kinds, cursor rules, order, capacity, zero rule | B: `orphan_records` | `format2_orphan_leaf` | Inode exists, link count and cursor agree (META2c) |
| Directory leaf | Dense disjoint slots, key order, keys below 2^62, inode, type, name length and bytes; key recomputation with the hash key as a separate check | B: `directory_entries`, `slotted_layout_is_dense` | `format2_dir_leaf` | Target type, link counts, reachability (META2c) |
| Extent leaf | Item lengths, written and unwritten states, logical and physical ranges, allocation and data generations, order, exact capacity and one past it, the 459-block dense example, slotted digest offsets | B: `mapping_items_in_extent_leaves`, `slotted_layout_is_dense`, `golden_bytes_at_known_offsets`, `digests_in_leaves_verify_against_data` | `format2_extent_leaf` | Ownership, overlap across leaves, bitmap agreement (META2c) |
| Binding and C8 | 64-byte binding, XXH64 seed 0, `LE64` at the payload-relative offset; a data-generation change alone keeps the binding | F: `n11_codeword_controls_and_xxh64_digests`, `binding_fields_each_change_the_digest`; J: `kind_two_binding_in_isolation` | `format2_extent_leaf`, `format2_inode` | Verification on read, `check --data` (INTEGRITY1) |
| Bitmap | Fixed bits of anchor, journal, bitmap and summary; bits past the group end; count 0 | B: `bitmap_and_summary_bodies` | `format2_bitmap` | Ownership against the trees (META2c) |
| Summary | Entry bounds, trailing zeros, envelope count (open question S1); comparison with a bitmap block only when supplied | B: `bitmap_and_summary_bodies` | `format2_bitmap` | Rebuild and report (META2b replay, META2c FSCK) |
| Tail record and selection | Slot parity, floor bound, counters, reserved bytes; slot states; the three transitions; contradictory pairs; flags (open question T1) | J: `epoch_and_floor_vectors`, `tail_slot_states`, `every_listed_pair_outcome`, `pair_rules_beyond_the_vectors`, `transition_predicate_over_the_five_tails`, `reachable_history_from_format` | `format2_journal` | Fallback to an older tail (Q7), freshness, publication order (META2b) |
| Descriptor | Count, homes, addresses, generations, kinds, padding, parity, epoch, data-check fields, ring budget | J: `descriptor_bodies`, `data_check_ring_budget` | `format2_journal` | Writing descriptors and the commit orders (META2b) |
| Expected position | Empty, incomplete, body invalid (open question D1), retired, earlier lap, larger sequence, future epoch, chain conflict | J: `successors_after_each_pair`, `successor_classification_order`; F: `n9_wrong_predecessor_is_a_typed_chain_conflict` | `format2_journal` | The scan, the decision table and installation (META2b); raw hybrid images at the cursor (Q6, Q7) |
| Images, C6 and C7 | Recomputed, stored and entry values all equal; type checks of each image; the raw final byte | B: `journal_image_bodies_use_their_type_checks`; J: `hybrid_images_with_data_check`; F: `n1_substituted_image`, `n4_n4b_trailer_and_body_damage`, `n8_raw_data_image_final_byte`, `generation_two_pair_and_isolated_mismatch` | `format2_journal` | Judging failures by coverage and successor (META2b) |
| Kind-2 binding | Every image first, then the binding; missing images as failures; a complete set that contradicts its binding as a contradiction; C7 alone never binds | J: `kind_two_binding_in_isolation`, `hybrid_images_with_data_check` | `format2_journal` | Hybrid enablement (open under Q6 and Q7) |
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
constraints require. It has not been measured. INTEGRITY1 still measures it
against the guardrails and may replace it.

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
guarantee. `Sole` reports one valid slot and leaves the fallback decision
to the caller, because Q7 is open. Replay is not implemented, so no test
claims that a valid pair leads to a safe recovery.

### Arithmetic fixtures and reachable history

The published tail vectors are isolated arithmetic: the existing tail has
`k` 2 and `c` 5, which a volume cannot reach from format.
`reachable_history_from_format` instead builds a history that the protocol
can produce: format (`k` 1, `c` 1), the first writable open with a final
recovery tail at epoch 1, commit 2 at `s + 3` with two images, a floor
record and a checkpoint tail, then commit 3 and a recovery that installs it
with a new epoch. Each publication passes `select_tail` with the expected
transition, and each descriptor passes `classify` at its expected position.
It stops at the codec boundary: it shows the bytes are consistent, not that
replay or recovery produce them. META2b must produce such histories from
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

## Open questions

These readings are provisional. Each is isolated in a test, marked in the
code and changes one check only. The original vectors are unchanged.

**S1, the envelope count of a summary block.** The
[free-space section](format1.md#free-space) gives bitmap blocks count 0 and
says nothing about summary blocks; the magic table lists only owner and
level. The codec requires the number of entries the block describes,
`min(1,007, M − 1,007 j)` for summary block `j`, and zero bytes after them.
Minimal example: the fixture group has `M = 1`, so its single summary
block has count 1; the same block with count 0 or 2 is refused
(`bitmap_and_summary_bodies`). The alternative is count 0, like the
bitmap. *Owner decision:* which count a summary block carries.

**T1, tail flags across a pair.** The
[adjacent-publications table](format1.md#adjacent-publications) says every
field it does not list is equal, and it lists no flags, so the codec
requires equal flags. Minimal example: the existing tail followed by a floor
tail that sets the clean bit is refused as `Contradictory` on the tail flags
(`pair_rules_beyond_the_vectors`). Under this reading no permitted
transition sets or clears the clean bit, so the bit keeps the value it had
at format. *Owner decision:* which transitions may change the clean bit.

**D1, a sealed descriptor whose body fails.** The
[expected-position table](format1.md#predecessor-chain) covers blocks that
fail C2 or the envelope, and valid descriptors. It has no row for a block
that passes C2 and the envelope and fails a body check, such as an unknown
kind. The codec ends the scan with `End::BodyInvalid` and reports the error,
as for an incomplete end. Such a block is never a chain conflict or a future
epoch, because those rules need a valid descriptor. Minimal example: the
successor with kind 7 at byte 92, resealed, at position 7
(`successor_classification_order`). The alternative is to refuse, since a
sealed but invalid descriptor cannot come from a torn write.
*Owner decision:* end of the ring or refusal.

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
- Kind-2 handling at the expected cursor is open under Q6 and Q7. The
  classification assumes a metadata-only journal, and the typed chain
  conflict applies only to genuine descriptors.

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
| `format2_node` | `check_range` against a parent range |
| `format2_inode` | Inline digest offsets lie within the fork; a record with C4 restored is canonical |
| `format2_dir_leaf` | `check_keys` with the volume's hash key |
| `format2_extent_leaf` | C8 verifies; a one-bit data flip or another inode refuses; a data-generation change keeps the binding |
| `format2_bitmap` | Free and longest-run counts against an independent count; a cleared fixed bit names its index; `Summary::compare` |
| `format2_journal` | Tail selection against a mirror model of the pair rules, including every transition with one field off; `classify` against six expectation cases; the ring budget; complete and incomplete image sets, with missing images as failures, a data flip as a failure of its entry, and a stray kind-2 image as a contradiction |

CI runs every existing target and the nine new ones with unchanged flags:
`-runs=4096 -max_len=4097 -len_control=0 -seed=13 -timeout=10
-rss_limit_mb=1024`. Locally, on the final code from an empty corpus with
those flags, all 15 targets passed. The nine new targets took between 2 and
29 seconds each, 78 seconds together, and the whole loop with builds took
162 seconds; the existing fuzz job's limit is 15 minutes. A further
60 seconds per new target at seed 29 ran 9,472 to 103,227 inputs each
without a failure.

The extent-leaf target found one encoder defect during development: a
refusal detected late in a slotted or inline encoding left a partial
encoding in the output. `slotted::write` and `InlineItems::encode` now zero
the output on every error, and `refused_encodings_leave_nothing_behind`
covers each encoder. The crashing input replays cleanly after the fix. The
same review found that refusals of the caller's input, such as too many
records, named no block address; they now name it.

The [fuzz table in format1.md](format1.md#untrusted-images) also lists
`format2_tree_walk`, `format2_xattr` and `format2_migrate`. They need tree
traversal (META2c), attributes (POSIX2) and migration, which belong to
later stages, and are not part of META2a.

## Legacy path

`legacy_probe_and_discover_refuse_version_2` writes two valid version-2
header copies and checks that the existing `probe`, `discover` and
`Header::decode` refuse them as an unsupported version 2. The probe reads
blocks 0 and 1 only. No default, CLI option or mount path reaches the
format 2 codecs.

## What META2b and META2c still need

- **META2b:** format-2 `mkfs`; writing descriptors, images and tails in
  both commit orders; the scan, the decision table and installation; the
  two recovery phases with the epoch and the floor; reading data-check
  blocks and verifying them with C8; the crash matrix; histories produced
  by real commit and recovery code and checked through these codecs; the
  owner's answers to S1, T1 and D1.
- **META2c:** tree loading and traversal with child levels and key ranges;
  link counts, directory sizes, parents and reachability; orphan
  processing; ownership of every block against the bitmap; summary rebuild;
  FSCK for format 2 and the `format2_tree_walk` fuzz target.
- **Outside META2:** the Q6 mechanism and the Q7 fallback policy, hybrid
  enablement, INTEGRITY1's measurement of XXH64 and CRC32C, and the freeze.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Pass |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Pass |
| `cargo test --workspace --locked` | Pass: 306 passed, 0 failed, 35 ignored, including all 56 format 2 tests |
| `cargo doc` with `-D warnings`, `cargo check -p astrafs-core --no-default-features` | Pass |
| No-OS builds for `x86_64-unknown-none`, `aarch64-unknown-none`, `riscv64gc-unknown-none-elf` | Pass |
| CI steps run from the workflow: headers and licenses, unsafe policy and core dependencies, fstests harness, guide doctests | Pass |
| Independent checker against 35 dumped blocks, as the CI step runs it | Pass |
| Fuzz workspace `fmt` and Clippy | Pass |
| 15 fuzz targets with the CI flags, and the nine new ones for 60 seconds each | Pass |
| Links and anchors in `doc/`, `git diff --check` | Pass |

Local limitations: the 35 ignored tests are the existing ones that need
`/dev/fuse` or run only in release CI, as on main. The mounted, PERF and
READ1 jobs were not run locally; this change does not touch their code.
The fuzz runs used a local nightly toolchain with `cargo-fuzz` 0.13.2. CI
repeats these checks except the 60-second fuzz runs, the link check and
`git diff --check`.
