#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan

# Matched trials for doc/format2-mount.md: v3, format 2 in three modes, ext4 and XFS,
# each as its own mount on the same disk. Needs root, loop devices and FUSE.
#
#   bash run.sh WORK [TRIALS]
#
# WORK is an empty directory on the disk to test. The rows go to WORK/matched.csv and
# WORK/mounts.csv. Build first:
#
#   cargo build --release --locked -p astrafs-linux --bins --example matched

set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin=${ASTRAFS_TARGET:-$here/../../../../target}/release
work=$(cd "$1" && pwd)
trials=${2:-6}
blocks=262144 # 1 GiB for all
mkdir -p "$work/mnt"
mnt=$work/mnt
echo "path,trial,workload,n,elapsed_ns,ops_s,p50_ns,p99_ns" > "$work/matched.csv"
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
	v3) "$bin/astrafs" format "$work/image" $blocks --incremental > /dev/null ;;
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
	v3) "$bin/astrafs" mount "$work/image" "$mnt" & ;;
	*) "$bin/astrafs" mount "$work/image" "$mnt" --experimental-format2 2> /dev/null & ;;
	esac
	pid=$!
	until mountpoint -q "$mnt"; do kill -0 "$pid"; done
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

trial() {
	local path=$1 number=$2 t0 t1 t2 t3 bytes peak=
	format "$path"
	start "$path"
	"$bin/examples/matched" prepare "$mnt"
	stop
	evict "$work/image"
	t0=$(now)
	start "$path"
	t1=$(now)
	"$bin/examples/matched" run "$mnt" "$number" | sed "s/^/$path,$number,/" >> "$work/matched.csv"
	bytes=$(written)
	[ -z "$pid" ] || peak=$(awk '/^VmHWM/ { print $2 }' "/proc/$pid/status")
	t2=$(now)
	stop
	t3=$(now)
	echo "$path,$number,$((t1 - t0)),$((t3 - t2)),$bytes,$peak" >> "$work/mounts.csv"
	case $path in
	ext4) e2fsck -fn "$work/image" > /dev/null 2>&1 ;;
	xfs) xfs_repair -n "$work/image" > /dev/null 2>&1 ;;
	*) "$bin/astrafs" check "$work/image" > /dev/null ;;
	esac
}

paths=(v3 format2 format2-digests format2-data-check ext4 xfs)
for ((t = 1; t <= trials; t++)); do
	# Each path is at each place once in six trials, and every second trial runs
	# backwards.
	for ((i = 0; i < ${#paths[@]}; i++)); do
		k=$(((i + t) % ${#paths[@]}))
		[ $((t % 2)) -eq 0 ] || k=$((${#paths[@]} - 1 - k))
		sync
		trial "${paths[$k]}" "$t"
	done
done
