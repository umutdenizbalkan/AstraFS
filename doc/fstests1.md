# AFS-FSTESTS1 · fstests baseline on the FUSE mount

> **The mount measured here was retired on 2026-12-30** ([AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone)). The results stay as the baseline. The mode `astrafs` of the
> harness, which made version 3, is gone, so [Reproduce](#reproduce) needs a checkout of [`f8af307`](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). The harness
> itself stays for format 2, with the modes `format2` and `ext4` ([results](posix1.md#fstests)).

**The current FUSE mount passed 80 of the 801 generic tests in fstests'
`auto` group.** fstests did not run 660 of them. Most of those need a
feature AstraFS lacks, or fstests refuses them for any FUSE filesystem.
57 failed and 4 ran past the 900-second limit. No daemon crashed, every
unmount was clean, and `fsck.astrafs -n` found both images clean after
every test. The same list on ext4 passed 382 tests, and its only
failure shared with AstraFS came from this sandbox.

This is a baseline for the [mainline track](roadmap.md#mainline-track),
not a pass rate. It changes no filesystem behavior. Each test's result,
likely cause and ext4 control result are in [fstests1.csv](fstests1.csv).
The [harness](#harness-design) lives in
[platform/linux/fstests](../platform/linux/fstests/run.sh).

## Results

| Outcome | AstraFS | ext4 control |
| --- | ---: | ---: |
| pass | 80 | 382 |
| fail | 57 | 8 |
| not run | 660 | 409 |
| timeout | 4 | 0 |
| crash | 0 | 0 |
| fsck damage | 0 | 2 |
| total | 801 | 801 |

"Not run" is fstests' own verdict, with its reason in the CSV. A test
records "crash" if any daemon it started died by a signal, panicked,
exited non-zero after mounting, hung after unmount or left a stale mount.
It records "fsck damage" if `fsck.astrafs -n` reported anything on either
image. These two outcomes override fstests' verdict. Neither occurred
on AstraFS. The two on ext4 come from the runner's read-only check after
shutdown tests. See the [control comparison](#control-comparison).

### Likely causes

Every non-pass result has one class and the milestone that should fix it.
The [summarizer](../platform/linux/fstests/summarize.py) applies fixed
rules to fstests' reason for a test that did not run. For a failure it
reads the output diff first and then the full log. The `evidence` column
quotes the line that decided. One failure needed a reproduction, noted
in its row.

| Likely cause | Milestone | Fail | Not run | Timeout | Crash | fsck damage |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| unsupported operations | not planned | 0 | 218 | 0 | 0 | 0 |
| fstests FUSE limits | KERNEL1 | 0 | 157 | 0 | 0 | 0 |
| missing POSIX metadata | POSIX1 | 35 | 82 | 0 | 0 | 0 |
| unsupported operations | META2 | 0 | 78 | 0 | 0 | 0 |
| xattrs, ACLs or quotas | POSIX2 | 0 | 59 | 0 | 0 | 0 |
| environment | environment | 1 | 49 | 0 | 0 | 0 |
| fixed capacity limits | META2 | 17 | 0 | 0 | 0 | 0 |
| unsupported operations | KERNEL1 | 0 | 17 | 0 | 0 | 0 |
| slow synchronous writes | untracked | 0 | 0 | 4 | 0 | 0 |
| unsupported operations | untracked | 4 | 0 | 0 | 0 | 0 |
| total | | 57 | 660 | 4 | 0 | 0 |

- **Missing POSIX metadata (POSIX1).** The format 2 mount [has it now](posix1.md#fstests), and this one does not. Setting times returns `EOPNOTSUPP`
  and every time reads as the epoch, so tests of `mtime`, `ctime` and
  `atime` updates fail. `chmod` and `chown` are refused. There are no
  symlinks, special files or birth times. The mount is always `noexec`
  with modes `0600` and `0700`. Running a file returns `EACCES`, and `mmap`
  with `PROT_EXEC`, the default of `xfs_io mmap`, returns `EPERM`.
- **Fixed capacity limits (META2).** The version 3 catalog is one fixed
  record of about 16 KiB, shared by inodes, names, mappings and free runs.
  Tests that create a few hundred files, deep trees or sparse files with
  many extents get `ENOSPC` on an almost empty 8 GiB image.
  generic/074 printed no `errno`. Repeating its `fstest -F` run gave
  `ENOSPC` on a 512-byte write into a sparse file.
- **xattrs, ACLs or quotas (POSIX2).** fstests checks each namespace and
  quota support and skips the test.
- **Unsupported operations.** The milestone column names the plan for
  each operation. `fallocate`, hole punching, zeroing, `FIEMAP` and
  `O_TMPFILE` belong to META2. Reflink, dedupe, encryption, fs-verity,
  casefolding, defragmentation, delayed allocation and 512-byte direct I/O
  are FORMAT1 non-goals, so they are marked "not planned". `FITRIM`, swap
  files and atomic writes need a kernel driver (KERNEL1). Two gaps have
  no milestone yet and are marked "untracked". Opening by file handle
  returns `ESTALE` once the kernel has dropped the inode or after a
  remount (generic/467, 477 and 777). A second mount of one image is
  refused, because the daemon locks the image (generic/732). The
  [work checklist](TODO.md#writeback-and-wider-linux-behavior) now
  records them.
- **fstests FUSE limits (KERNEL1).** This class extends the requested
  list. fstests refuses these tests for `FSTYP=fuse` or because the
  device is an image file, not a block device, so no AstraFS code ran.
  Examples are shutdown, freeze, idmapped mounts, DAX and log devices, and
  `_scratch_mkfs_sized`, which fstests cannot do for FUSE.
- **Environment.** A failure or timeout on AstraFS whose test also failed
  or timed out on the ext4 control: only generic/394. The 49 not-run
  results here stop at something this machine lacks before they reach a
  filesystem feature. xfsprogs 6.6 lacks `exchangerange` and six other
  `xfs_io` commands or options. `fsverity`, `duperemove`, `accton`, fio 3.38 and the
  `scsi_debug` module are missing, and one fstests helper did not build.
  There is no debugfs, no cgroup2 mount and no `F_SETDELEG`, and the
  8 GiB scratch image is below a 16 GiB minimum in two tests. Several of
  these would stop at an AstraFS limit next, for example the 11 fs-verity
  tests.
- **Timeout.** See [timeouts](#timeouts).

No result is classed as unknown. The classes are likely causes, not
diagnoses. Each one names the first missing feature a test reached, and
a test can need more than one.

### Crashes and fsck damage

None. The harness started 2,938 daemons across the 801 tests. All exited
with status 0 after their unmount. No log contained a panic, no daemon
stayed alive after its unmount, no mountpoint answered
`ENOTCONN` and the kernel wrote no core dump. `fsck.astrafs -n` found the
TEST and SCRATCH images clean after every test, including the four
timeouts. No bug from this run needs fixing before the FORMAT1
implementation.

This covers what fstests reached. Most tests did not run, and a test
that hits `ENOSPC` early exercises little after that.

### Timeouts

Four tests gave no verdict within 900 seconds. Each passed on ext4. Their
daemons stayed busy, unmounted cleanly after the limit, and both images
were clean.

| Test | What it writes |
| --- | --- |
| generic/069 | Six `O_APPEND` writers add 4-byte integers, about 3.05 million appends in all |
| generic/551 | 100 rounds of up to 64 random asynchronous direct writes, each verified |
| generic/694 | A 4 GiB file, written in full because `fallocate` is unsupported |
| generic/701 | A 5 GiB file, written the same way, then truncated to 4 GiB |

The write-through mount sends every write to the daemon, which commits it
before replying. On a fresh 8 GiB image mounted alone through the test
helper, `xfs_io -ft -c "pwrite 0 256m"` wrote 4 KiB requests at
4.28 MiB/s, or 1,095.8 requests a second. At that rate 4 GiB takes about
16 minutes, longer than the limit before any check starts. If a 4-byte
append cost the same as a 4 KiB write, generic/069 would need about
46 minutes. That figure is an estimate. The class is "slow synchronous
writes", which no milestone tracks yet. The [work checklist](TODO.md#writeback-and-wider-linux-behavior)
records it. Writeback mode was not tested.

### Control comparison

The ext4 control ran the same 801 tests with the same runner, on two
loop devices per shard. It passed 382, failed 8 and did not run 409, with
no timeouts.

| AstraFS | ext4 control | Tests |
| --- | --- | ---: |
| not run | not run | 407 |
| not run | pass | 244 |
| pass | pass | 78 |
| fail | pass | 56 |
| not run | fail | 7 |
| timeout | pass | 4 |
| not run | fsck damage | 2 |
| pass | not run | 2 |
| fail | fail | 1 |

- 56 tests failed and 4 timed out on AstraFS but passed on ext4. They are
  AstraFS results.
- 244 tests did not run on AstraFS but passed on ext4. Their classes name
  the features AstraFS lacks or that fstests refuses for FUSE.
- generic/394 failed on both. It lowers a file-size limit with `ulimit`,
  which this sandbox refuses with `cannot modify limit`. It is the one
  failure classed as environment.
- The other seven ext4 failures are tests that did not run on AstraFS.
  generic/530, 531 and 564 hit the same `ulimit` refusal. generic/398
  needs `keyctl`, which is not installed. generic/044, 045 and 046 found
  files with a non-zero size but no extents after a shutdown.
- generic/461 and 623 shut ext4 down. fstests passed them, but the runner's
  read-only `e2fsck -fn` skips journal recovery and so reports damage.
  This is how the runner checks ext4, not damage.
- generic/525 and 565 passed on AstraFS but did not run on ext4, which
  refuses their huge file size and cross-device `copy_file_range`.

### Results that vary

`fsstress` and `fsx` pick random seeds, and four shards share the CPU.
generic/013 passed in a serial trial run and failed in this run, when
its third `fsstress` pass hit `ENOSPC`. A test near a capacity limit or
the timeout can flip between runs. Compare classes rather than single
tests, and rerun a test alone before acting on it.

## Setup

### Environment

- Firecracker microVM: Linux `6.18.44-fc-v2836`, x86-64, four vCPUs of an
  `Intel(R) Xeon(R) Processor @ 2.10GHz`, 15.7 GiB RAM, Ubuntu 24.04.5.
  The kernel has no device-mapper. XFS, ext4, FUSE and loop devices
  work.
- One 256 GiB virtio disk, `/dev/vda`, with a write-back cache, the
  `mq-deadline` scheduler and 512-byte logical sectors. The root ext4 is
  mounted `rw,relatime,discard,nobarrier`. Images and loop files are
  sparse files on it.
- Both runs took place on 2026-12-18. AstraFS ran from 08:16 to 09:15
  UTC, and the ext4 control followed and ended at 09:40 UTC.
- fstests ran as root. `check` cannot lower its own OOM score in this
  sandbox, and prints one `Permission denied` line per run. There is no
  systemd, so fstests runs without scopes.
- util-linux 2.39.3, e2fsprogs 1.47.0, xfsprogs 6.6.0, fuse3 3.14.0,
  fio 3.36, dbench 4.00, GCC 13.3.0, Python 3.13.18 and Rust 1.97.0.

### fstests revision

fstests is commit `71641219a506ac62bfa231592394265ca812670e` of
2026-11-10, "generic: check that RWF_DONTCACHE I/O drops its folios". It
was cloned from the [GitHub mirror](https://github.com/kdave/xfstests)
because this environment could not reach `git.kernel.org` at the time.
On 2026-12-21 the same commit, with tree
`7080c5651be398ecf1103a588c9a1ca1022a5844`, was the `master` head of the
[kernel.org repository](https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git).
It was built unchanged with `make`. The users `fsgqa`, `fsgqa2` and
`123456-fsgqa` and the group `fsgqa` exist as fstests requires. The test list is every entry of
`tests/generic/group.list` in the `auto` group: 801 tests.

### AstraFS

- Source: `main` at `65b5bbb`, after PR #36, with no changes to
  `platform/linux/src` or `core`. Release binaries built with
  `cargo build --release --locked -p astrafs-linux --bins`. SHA-256 of
  `astrafs` was
  `7b5cbec7b50539026c4ef39a09fe157888f5ab751ffd86703bc75a1381c6106e`,
  and of `astrafs-fsck`
  `8be0f0caf3bc3626cb5525a3f959a32124a06769bb6e4796f38687f7296126ac`.
- Layout: version 3, `astrafs format IMAGE 2097152 --incremental`, an
  8 GiB image of 4 KiB blocks. Version 3 has the largest single-root
  catalog of the current layouts, four record pages, publishes
  incrementally and is the layout PERF1 measured. Version 4 splits a
  volume into independent group roots, and fstests needs one namespace.
- Mount: `astrafs mount IMAGE DIR`, write-through, with its fixed options
  `default_permissions,nodev,nosuid,noexec,noatime,rw`. Writeback mode
  was not tested.

### Configuration

The [config template](../platform/linux/fstests/local.config) follows
fstests' `README.fuse`: `FSTYP=fuse`, `FUSE_SUBTYP=.astrafs`,
`TEST_DEV` and `SCRATCH_DEV` are the two image paths, and no mount options
are added. fstests runs `mount -t fuse.astrafs IMAGE DIR`, and mount(8)
calls the test helper.

## Harness design

| File | Role |
| --- | --- |
| [mount.fuse.astrafs](../platform/linux/fstests/mount.fuse.astrafs) | Test-only mount(8) helper. Not shipped; TOOLS1 keeps helpers out of the image CLI. |
| [mount-source.c](../platform/linux/fstests/mount-source.c) | Test-only preload that makes the mount report the image path as its source. |
| [local.config](../platform/linux/fstests/local.config) | fstests configuration for the AstraFS and ext4 modes. |
| [run.sh](../platform/linux/fstests/run.sh) | Setup, per-test runner, shards and teardown. Its mode `format2` runs the [format 2 mount](format2-mount.md#fstests). |
| [summarize.py](../platform/linux/fstests/summarize.py) | xunit parsing, classification, tables and the comparison of two runs. |

**Mount helper.** mount(8) passes `IMAGE DIR -o OPTIONS`. The helper
accepts `rw`, `defaults`, `nosuid`, `nodev`, `noexec` and `noatime`, which
the mount always applies. It maps `writeback` and `group=N` to
`--writeback` and `--group N`. Any other option is refused by name with
exit status 32, for example `ro` and `relatime`. It also refuses an image
that is already mounted, because the daemon locks the image. It starts
`astrafs mount` in its own session with output appended to a log, waits
up to 30 seconds for the mount and returns 0 or 32. A small wrapper
records the daemon's exit status, with 128 plus the signal number for a
signal, and allows core dumps.

**Mount source.** fstests finds its mounts by source. `findmnt` must list
`TEST_DEV` or `SCRATCH_DEV`, and `_test_unmount` unmounts by that path.
The AstraFS mount reports the source `astrafs`, or for format 2 a [source for
each session](format2-mount.md#which-mount-is-ours), and as root fuser calls
mount(2) directly. The helper therefore preloads
[mount-source.c](../platform/linux/fstests/mount-source.c), which replaces
that source with the image path for FUSE mounts only. Since AFS-META2c-FIX2 a
format 2 mount finds itself by its source, so the library also gives the
daemon a table of mounts with the original one. No AstraFS code
changes, and the [boundary audit](harden4.md#dependency-scope) records the
preload. The product fix is for the mount to report the image path itself.
It is [tracked](TODO.md#writeback-and-wider-linux-behavior).

**One test at a time.** For `FSTYP=fuse`, fstests never formats a device.
The runner therefore gives every test fresh images and then:

1. runs `./check -R xunit generic/NNN` under `timeout -k 30 900`;
2. unmounts everything below the shard directory, deepest first. A
   mount that answers `ENOTCONN` is recorded as stale and removed with
   `fusermount3 -uz`. A busy mount is retried after `fuser -km`, then
   detached lazily;
3. waits up to 60 seconds for each daemon. A daemon still alive is sent
   `SIGABRT` for a core dump, then `SIGKILL`, and recorded as hung;
4. keeps fstests' output, the daemon logs, exit statuses and any core;
5. runs `fsck.astrafs -n` on both images and records each result apart
   from fstests' verdict;
6. writes one CSV row.

A test that reformats SCRATCH several times sees the same filesystem
each time, because fstests' `_scratch_mkfs` does nothing for FUSE.

**Shards.** Four shards take every fourth test, each in a private mount
namespace, as fstests' `check-parallel` does. The two tests in fstests'
`unreliable_in_parallel` group ran alone afterwards. The whole AstraFS run
took 59 minutes of wall time and 3.07 hours of test time.

**ext4 control.** The same list runs with `FSTYP=ext4` on two loop devices
per shard, each backed by an 8 GiB sparse file, formatted with
`mkfs.ext4` before every test. fstests checks ext4 itself after each test.
The runner's own `e2fsck -fn` skips a SCRATCH device without a filesystem,
because `check` wipes it before every test, and records it as `wiped`.

## Reproduce

As root on Linux with FUSE 3, loop devices and fstests' build
dependencies:

```sh
cargo build --release --locked -p astrafs-linux --bins
git clone https://github.com/kdave/xfstests.git xfstests-dev
git -C xfstests-dev checkout 71641219a506ac62bfa231592394265ca812670e
make -C xfstests-dev -j"$(nproc)"
groupadd fsgqa
useradd -m -g fsgqa fsgqa
useradd fsgqa2
useradd 123456-fsgqa
export FSTESTS_DIR=$PWD/xfstests-dev FSTESTS_WORK=/var/tmp/astrafs-fstests
h=platform/linux/fstests
bash $h/run.sh setup
bash $h/run.sh list auto > auto.txt
bash $h/run.sh list unreliable_in_parallel > serial.txt
grep -vxF -f serial.txt auto.txt > parallel.txt
for mode in astrafs ext4; do
	bash $h/run.sh run $mode 4 parallel.txt
	bash $h/run.sh serial $mode serial.txt
done
python3 -I $h/summarize.py merge $FSTESTS_WORK/astrafs/results.csv \
	$FSTESTS_WORK/ext4/results.csv $FSTESTS_WORK/astrafs doc/fstests1.csv
python3 -I $h/summarize.py table doc/fstests1.csv
bash $h/run.sh teardown
```

`setup` builds the preload, installs the helper as
`/sbin/mount.fuse.astrafs` and points core dumps at the work directory.
`teardown` removes the helper and restores the core pattern. A shard that
stops can be restarted with the same command. It skips tests that
already have a row.

## Limits

- One run on one virtual machine. The results describe this kernel,
  fstests revision, layout and cache mode.
- Many tests did not run because fstests decides by `FSTYP=fuse` without
  probing AstraFS, for example for `chmod`, `chown` and `mknod`. Their
  class names the AstraFS feature that is also missing.
- fstests' `shared` group and the filesystem-specific groups were not run.
- The 900-second limit and four parallel shards affect timing results. A
  timeout is not a hang: the daemons stayed busy and unmounted cleanly.
- The checks cover the daemon's exit status, its log, the kernel's mount
  state and an offline check of both images. A wrong result that fstests
  does not detect is not covered.
