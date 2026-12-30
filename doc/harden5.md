# AFS-HARDEN5 · Linux cache, cancellation and recovery limits

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

This milestone covers private regular images in write-through and experimental
writeback mode. The disk format and journal ordering are unchanged. The
[management roadmap](management.md) keeps direct USB access and Linux
boot integration separate from these image tests.

## Mapped bytes and invalidation

The [mounted regression](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/sparse.rs) holds a
shared mapping across twelve shrink and regrow cycles per mode. It first
faults a nonzero tail into the original mapping. A second thread establishes
an overlapping mapping before the resizer starts. The two stores use
distinct pages below the shortest EOF. The second store can race the size
changes. After the join, the original mapping must see a zero at the old
tail. A separate descriptor compares a sparse copy and a direct read against
the expected prefix and zeroes, then verifies them again after remount.

The working set touches 32 MiB in bounded steps. In a disposable four-vCPU
Linux 6.12.117 guest, the four new mounted tests ran as UID 1000 in a cgroup
with a 24 MiB memory.high threshold and 120 MiB maximum. The run recorded
824 high events and zero OOM events. This measures the test group as a whole.
It does not prove eviction of a particular page or progress under every
reclaim schedule. Normal CI runs the same tests without imposing the guest
memory policy.

The [adapter](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks.rs) explicitly returns
`EOPNOTSUPP` for fallocate, including hole punching. A failed aligned punch
over a dirty mapped byte and an unaligned punch over synced data must keep
size and contents across remount. Precise mounted sparse seeks stay disabled.
Preserve the [AFS-F01 behavior](harden2.md#sparse-copy-correctness) until the
kernel and daemon agree on dirty ranges.

## Read cancellation

Each mount tracks at most six [read replies](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks/pending.rs).
Four workers can hold reads. One command can wait at the dispatcher and
one at the event loop. Register before handing off. A read completion and
a delivered interrupt compete to take the sole reply. The winner sends
bytes, an error or `EINTR` outside the registry mutex. A cancelled ticket
retains its slot until the command drains. A late completion cannot use a
new request's reply, including after ID reuse.

[Race tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks/pending.rs) check single
ownership, saturation, repeated cancellation and ID reuse. The [backing
fixture](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs) withholds four distinct
reads, kills one waiting client and requires its exit before returning any
backing bytes. The other three reads complete with the correct contents.
A later truncate, sync, unmount and offline check must succeed.

Cancellation detaches a read client. It cannot revoke a synchronous device
call. The worker retains its storage guard until it drains. The single event
loop can still be blocked handing off a command. Interrupts outside the
registered read window do not abort mutations or establish delivery. Forced
shutdown, lost lookup or open replies and unbounded stalls remain open.
See the [ownership audit](harden4.md#ownership-and-cleanup).

## Recovery admission

Two fields extend [RecoveryLimits](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/recovery/limits.rs).
Callers using exhaustive Rust literals must supply them or use
`..RecoveryLimits::default()`. The defaults accept existing formats.

| Limit | Default | Enforcement |
| --- | --- | --- |
| `scan_groups` | 64 | After header validation, before visiting any journal or delivering a partial report in volume inspection, diagnosis or repair. A legacy volume counts as one. An explicitly selected single journal does not scan siblings. |
| `catalog_pages` | 4 | Per snapshot after parsing the root, before reading dependent home pages or installing redo. Compact snapshots have zero record pages. The separate redo budget bounds log payloads already loaded. |

The [paged](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged.rs), [grouped](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/groups.rs)
and [Linux](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/images/groups.rs) tests exercise exact
limits, one-below refusal and successful retry, including inherited pages
and pending publications. The [group repair property](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/fuzz/fuzz_targets/group_repair.rs)
varies group, damage position, evidence, budgets and fault timing. It compares
preview with application, requires read-only refusal, reopens durable bytes
after interruption and checks whole-image equality and repeat behavior.
The six short CI campaigns complement deterministic regressions. They do
not qualify arbitrary hostile images or correlated media damage.

## Large files

The [dense stream test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/large_file.rs) writes an
offset-dependent pattern in bounded chunks to a new incremental image.
It syncs, drops the session, checks allocation offline, reopens and compares
every byte, including EOF. A local release run verified 6,442,450,961 bytes
in 1,572,865 data blocks. CI runs a smaller unaligned stream. The mounted
test independently crosses the 32-bit offset boundary with a sparse file,
then checks remount, partial truncation and zero-filled regrowth. These are
different workloads. Neither test plays a movie or writes a physical device.

## Reproduction

Run the [workspace checks](README.md#verification) and the [mounted
suite](linux.md#verification). For the dense test, choose a positive byte
count and a temporary filesystem with room for the stream, image metadata
and host overhead. The fixture removes its private image on normal exit.

```sh
ASTRAFS_STREAM_BYTES=6442450961 cargo test --release --locked -p astrafs-linux \
  --test large_file -- --ignored --nocapture
cargo +nightly fuzz run group_repair -- -runs=4096 -max_len=4097 \
  -len_control=0 -seed=13 -timeout=10 -rss_limit_mb=1024
```

The second command requires the [coverage runner](harden3.md#evidence).
