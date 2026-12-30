#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan

# Matched trials for doc/format2-mount.md: format 2 in three modes, ext4 and XFS, each as
# its own mount on the same disk, and on request v3. Needs root, loop devices and FUSE.
#
#   bash run.sh [--v3] WORK [TRIALS]
#   bash run.sh [--v3] --order [TRIALS]    # Print the order of the runs, and do nothing.
#
# WORK is an empty directory on the disk to test. The rows go to WORK/matched.csv and
# WORK/mounts.csv. Build first:
#
#   cargo build --release --locked -p astrafs-linux --bins --example matched
#
# v3 is the retired format with the incremental catalog, the reference of the registered
# thresholds. This source no longer has it. With --v3, ASTRAFS_V3_BIN names the program
# `astrafs` built in a clean checkout of the last revision that has it:
#
#   git worktree add --detach DIR f8af307d37038dbf377583c4e2ee0487c0fe2b6a
#   (cd DIR && cargo build --release --locked -p astrafs-linux --bins)
#   ASTRAFS_V3_BIN=DIR/target/release/astrafs bash run.sh --v3 WORK
#
# Every call for v3 goes to that program and no other call does. It is checked before
# anything is written, and WORK/v3.txt has its revision and SHA-256.
#
# For doc/metaperf1.md: with the target directory of an older build in ASTRAFS_BASE, each
# format 2 path also runs with that build right before or after, as `path@base`, and the
# rows end with the processor time of the server. MATCHED_MORE=1 adds the overwrites with
# equal starting layouts and the removals, on an image of their own.
#
# For doc/integrity1.md: MATCHED_CPU=1 adds the processor time without another build, and
# MATCHED_SMALL=1 the 4 KiB overwrites with a mapping in the inode and in a tree.

set -euo pipefail

# The order of all runs: the trial, the path and the build, one line for each run. Six
# trials are a square: each path is once at each place, each of two paths is before the
# other in three trials, and each path follows each other one directly in one trial.
# ../../tests/matched_order.rs checks what this prints. Without --v3 its runs are left out
# and nothing else changes: of two other paths, each is still first in three trials.
paths=(v3 format2 format2-digests format2-data-check ext4 xfs)
row=(0 1 5 2 4 3)
order() {
	local n=${#paths[@]} t i k builds build
	for ((t = 0; t < $1; t++)); do
		for ((i = 0; i < n; i++)); do
			k=$(((row[i] + t) % n))
			[ "$with_v3${paths[$k]}" != v3 ] || continue
			builds=own
			case ${paths[$k]} in
			v3 | ext4 | xfs) ;;
			*) if [ -n "${ASTRAFS_BASE-}" ]; then
				# Each build goes first in three of six trials of a path. The next six
				# trials have the other order at each place.
				builds="own base"
				[ $(((t + k + t / n) % 2)) -eq 0 ] || builds="base own"
			fi ;;
			esac
			for build in $builds; do echo "$((t + 1)) ${paths[$k]} $build"; done
		done
	done
}
with_v3=
if [ "${1-}" = --v3 ]; then
	with_v3=yes
	shift
fi
if [ "${1-}" = --order ]; then
	order "${2:-6}"
	exit
fi

here=$(cd "$(dirname "$0")" && pwd)
own=${ASTRAFS_TARGET:-$here/../../../../target}/release
base=${ASTRAFS_BASE:+$ASTRAFS_BASE/release}
cpu=$base${MATCHED_CPU-}
matched=$own/examples/matched # The same for both builds.
bin=$own
work=$(cd "$1" && pwd)

# Whether ASTRAFS_V3_BIN is what it has to be: built in a clean checkout of the pinned
# revision, no copy of the program under test, and a maker of v3 images. A checkout that has
# moved after the build is not noticed by the first, but by the last if it lost v3.
v3_revision=f8af307d37038dbf377583c4e2ee0487c0fe2b6a
v3=${ASTRAFS_V3_BIN-}
die() {
	echo "run.sh: $*" >&2
	exit 1
}
# The pinned program reads it, and it has the incremental catalog.
is_v3() { [[ $("$v3" inspect "$1" 2>&1) == *catalog=Incremental* ]]; }
check_v3() {
	local dir found probe made=
	[ -n "$v3" ] || die "--v3 needs ASTRAFS_V3_BIN, a build of $v3_revision"
	[ -f "$v3" ] && [ -x "$v3" ] || die "ASTRAFS_V3_BIN: $v3 is no program"
	v3=$(realpath "$v3")
	dir=$(dirname "$v3")
	found=$(git -C "$dir" -c safe.directory='*' rev-parse HEAD 2> /dev/null) ||
		die "ASTRAFS_V3_BIN: $v3 is not in a checkout of $v3_revision"
	[ "$found" = $v3_revision ] ||
		die "ASTRAFS_V3_BIN: the checkout of $v3 is at $found and not at $v3_revision"
	[ -z "$(git -C "$dir" -c safe.directory='*' status --porcelain --untracked-files=no)" ] ||
		die "ASTRAFS_V3_BIN: the checkout of $v3 has changes"
	# ASTRAFS_BASE can be that revision too, for its format 2.
	! cmp -s "$v3" "$own/astrafs" || die "ASTRAFS_V3_BIN is the program under test"
	probe=$(mktemp -d)
	! "$v3" format "$probe/image" 128 --incremental > /dev/null 2>&1 || ! is_v3 "$probe/image" || made=yes
	rm -rf "$probe"
	[ -n "$made" ] || die "ASTRAFS_V3_BIN: $v3 makes no v3 image"
}
if [ -n "$with_v3" ]; then
	check_v3
	echo "revision=$v3_revision sha256=$(sha256sum "$v3" | cut -d' ' -f1)" > "$work/v3.txt"
fi

trials=${2:-6}
blocks=262144 # 1 GiB for all
mkdir -p "$work/mnt"
mnt=$work/mnt
echo "path,trial,workload,n,elapsed_ns,ops_s,p50_ns,p99_ns${cpu:+,processor_ns,user_ns}" > "$work/matched.csv"
echo "path,trial,mount_ns,unmount_ns,written_bytes,peak_kib" > "$work/mounts.csv"

# Leave no mount behind after an error.
pid= loop=
trap '[ -z "$pid$loop" ] || stop' EXIT

now() { date +%s%N; }

# Drop the cached pages of one file, and nothing else of the host.
evict() { sync "$1"; dd if="$1" iflag=nocache count=0 status=none; }

format() {
	rm -f "$work/image"
	case $1 in
	v3) "$v3" format "$work/image" $blocks --incremental > /dev/null ;;
	format2) "$bin/astrafs" format "$work/image" $blocks --experimental-format2 ;;
	format2-digests) "$bin/astrafs" format "$work/image" $blocks --experimental-format2 --experimental-digests ;;
	format2-data-check) "$bin/astrafs" format "$work/image" $blocks --experimental-format2 --experimental-data-check ;;
	ext4 | xfs)
		truncate -s $((blocks * 4096)) "$work/image"
		if [ "$1" = ext4 ]; then
			mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$work/image"
		else
			mkfs.xfs -q -f "$work/image"
		fi
		;;
	esac > /dev/null 2>&1
	[ "$1" != v3 ] || is_v3 "$work/image" || die "the image of v3 is none"
}

# Mounts, and sets pid or loop.
start() {
	pid= loop=
	case $1 in
	ext4 | xfs)
		loop=$(losetup -f --show "$work/image")
		before=$(sectors)
		mount -o noatime "$loop" "$mnt"
		return
		;;
	v3) "$v3" mount "$work/image" "$mnt" & ;;
	*) "$bin/astrafs" mount "$work/image" "$mnt" --experimental-format2 2> /dev/null & ;;
	esac
	pid=$!
	until mountpoint -q "$mnt"; do kill -0 "$pid"; done
	[ "$1" != v3 ] || [ "/proc/$pid/exe" -ef "$v3" ] || die "another program serves v3"
}

stop() {
	if [ -n "$pid" ]; then
		fusermount3 -u "$mnt"
		wait "$pid"
	else
		umount "$mnt"
		losetup -d "$loop"
	fi
	pid= loop=
}

# Bytes to the image. `write_bytes` of a process counts whole folios of the host's page
# cache, so this is what the server passed to write(2), less the 4 MiB of read replies.
# The other replies are a few hundred bytes for each request. A loop device counts from
# the start of the host, so its count before the mount is taken off.
sectors() { awk '{ print $7 * 512 }' "/sys/block/${loop#/dev/}/stat"; }
written() {
	if [ -n "$pid" ]; then
		awk '/^wchar/ { print $2 - 4194304 }' "/proc/$pid/io"
	else
		echo $(($(sectors) - before))
	fi
}

rows() { sed "s/^/$1,$2,/" >> "$work/matched.csv"; }

check() {
	case $1 in
	ext4) e2fsck -fn "$work/image" > /dev/null 2>&1 ;;
	xfs) xfs_repair -n "$work/image" > /dev/null 2>&1 ;;
	v3) "$v3" check "$work/image" > /dev/null ;;
	*) "$bin/astrafs" check "$work/image" > /dev/null ;;
	esac
}

# The arguments are the label, the trial and the path without its build.
trial() {
	local path=$3 number=$2 t0 t1 t2 t3 bytes peak=
	format "$path"
	start "$path"
	"$matched" prepare "$mnt"
	stop
	evict "$work/image"
	t0=$(now)
	start "$path"
	t1=$(now)
	[ -z "$cpu" ] || [ -z "$pid" ] || export MATCHED_PID=$pid
	"$matched" run "$mnt" "$number" | rows "$1" "$number"
	bytes=$(written)
	[ -z "$pid" ] || peak=$(awk '/^VmHWM/ { print $2 }' "/proc/$pid/status")
	t2=$(now)
	stop
	t3=$(now)
	echo "$1,$number,$((t1 - t0)),$((t3 - t2)),$bytes,$peak" >> "$work/mounts.csv"
	check "$path"
	[ -z "${MATCHED_SMALL-}" ] || small "$@"
	[ -z "${MATCHED_MORE-}" ] || more "$@"
	unset MATCHED_PID
}

small() {
	format "$3"
	start "$3"
	[ -z "$cpu" ] || [ -z "$pid" ] || export MATCHED_PID=$pid
	"$matched" small "$mnt" "$2" | rows "$1" "$2"
	stop
	check "$3"
}

more() {
	local path=$3 number=$2 i all
	format "$path"
	start "$path"
	[ -z "$cpu" ] || [ -z "$pid" ] || export MATCHED_PID=$pid
	all=("fragmented fsync" "fragmented fdatasync" "long fsync" "long fdatasync" remove)
	# The fixed catalog of v3 holds neither an extent for each block nor the small files.
	[ "$path" != v3 ] || all=("long fsync" "long fdatasync")
	for ((i = 0; i < ${#all[@]}; i++)); do
		set -- "$1" "$number" ${all[$(((i + number) % ${#all[@]}))]}
		if [ "$3" = remove ]; then
			"$matched" remove "$mnt" "$number"
		else
			"$matched" overwrite "$mnt" "$3" "$4" "$number"
		fi | rows "$1" "$number"
	done
	stop
	check "$path"
}

mapfile -t runs < <(order "$trials")
for run in "${runs[@]}"; do
	read -r t path build <<< "$run"
	sync
	if [ "$build" = base ]; then
		bin=$base
		trial "$path@base" "$t" "$path"
	else
		bin=$own
		trial "$path" "$t" "$path"
	fi
done
