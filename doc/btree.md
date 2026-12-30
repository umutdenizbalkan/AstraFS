# AFS-CORE3 ordered metadata indexes

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

[The B+ tree](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/btree.rs) maps ordered, copyable keys to 64-bit
values. It borrows a fixed pool of pages, works without a heap or OS and
requires exclusive access for mutations. The pool is volatile. Creating a tree
initializes an empty root and discards any previous contents.

## Example

```rust
use astrafs_core::{BPlusTree, TreeError, TreePage};

fn main() -> Result<(), TreeError> {
    let mut pages = [TreePage::<u64, 4>::default(); 3];
    let mut tree = BPlusTree::new(&mut pages)?;
    for key in [10, 30, 20, 50, 40] {
        tree.insert(key, key * 2)?;
    }
    assert_eq!(tree.get(20), Some(40));
    assert_eq!(tree.insert(20, 41)?, Some(40));
    assert_eq!(tree.floor(29), Some((20, 41)));
    assert_eq!(tree.lower_bound(29), Some((30, 60)));
    assert!(tree.range(20..40).eq([(20, 41), (30, 60)]));
    assert_eq!(tree.remove(20), Some(41));
    Ok(())
}
```

## Page and ordering invariants

- Each branch entry consists of the exact minimum key of one child and a
  pool index. Only leaves store user values. Equal keys replace their previous
  values. A composite key can distinguish records with the same primary field.
- Search descends into the last child whose minimum is at most the query.
  A key below the global minimum follows the leftmost path. Range scans seek
  once and then follow leaf links. Exclusive endpoints require no arithmetic
  on the keys. Empty and inverted ranges yield no records.
- The capacity per page is even and at least four. Every non-root page is
  at least half full. The root can be an empty leaf or a branch with at least
  two children. All leaves have the same depth.
- The default 64-bit key page holds 254 records or child links. The size
  index holds 168 composite keys per page. Compile-time assertions bound
  these two in-memory page types to 4096 bytes. Custom types can be larger.
  Pool indexes are private memory references. Never serialize the Rust layout.
- Insertions count the consecutive full pages on the descent path, including
  room for a new root if needed. A shortage returns `OutOfPages` before any
  mutation. Replacing a value still works with no spare pages.
- After deletion, a short page borrows one entry from a sibling with room
  to lend or merges with a sibling at minimum occupancy. The tree repairs
  parent minima and leaf links and recycles retired pages. A root with one
  child collapses. An empty tree still uses one page.

Search uses binary search within each page. Insertion and removal can move
up to one page of entries per level. Mutations use a fixed path buffer of
two machine words per bit of a pool index, bounded by the minimum branching
factor of two. No recursive traversal is needed in the core.

## Free-space views

[FreeSpace::index](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/allocator/index.rs) builds two read-only trees
from one shared borrow of the [CORE2 map](allocator.md). The address index
stores start to exclusive end. The size index stores (length, start) to end.
If either pool fills, the caller receives no partial view and can reuse both
buffers. The original map is unchanged.

```rust
use astrafs_core::{FreeSpace, Geometry, SizeIndexPage, TreePage};

let mut slots = [None; 4];
let mut space = FreeSpace::for_empty_volume(Geometry::new(32).unwrap(), &mut slots).unwrap();
let taken = space.allocate(5, 8).unwrap();
let mut address = [TreePage::default()];
let mut size = [SizeIndexPage::default()];
let view = space.index(&mut address, &mut size).unwrap();
assert_eq!(view.containing(8), None);
assert_eq!(view.containing(13).unwrap().end(), 32);
assert_eq!(view.smallest_at_least(4).unwrap().start(), 2);
space.release(taken).unwrap();
```

`containing` rejects holes even when a predecessor exists. The size query
returns the shortest qualifying run, breaking ties by lowest start. It does
not check alignment or consume space. The allocator retains its existing
first-fit policy. A view must be rebuilt after a mutation. Rust prevents use
of a stale view, as illustrated by this example that must fail to compile.

```compile_fail,E0502
use astrafs_core::{FreeSpace, Geometry, SizeIndexPage, TreePage};

let mut slots = [None; 4];
let mut space = FreeSpace::for_empty_volume(Geometry::new(32).unwrap(), &mut slots).unwrap();
let mut address = [TreePage::default()];
let mut size = [SizeIndexPage::default()];
let view = space.index(&mut address, &mut size).unwrap();
space.allocate(1, 1).unwrap();
let _ = view.containing(2);
```

## Verification and limits

[Structural tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/btree/tests.rs) check parent minima, occupancy,
leaf depth and order, sibling links, root collapse and the complete partition
of live and free pages. They exercise a three-level default tree with 65,536
records and compare 50,000 mixed operations with Rust's `BTreeMap`.
[Public API tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/btree.rs) cover range boundaries, pool
exhaustion, duplicate sizes and comparisons with linear CORE2 queries.

CORE3 does not change the [v0 header](v0.md). Durable page encoding, coordinated
updates to both free-space trees, crash recovery and concurrent mutation remain
on the [work checklist](TODO.md).
