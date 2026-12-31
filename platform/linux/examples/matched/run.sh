#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan

# Matched trials for doc/format2-mount.md: format 2 in three modes, ext4 and XFS, each as
# its own mount on the same disk, and on request v3. Needs root, loop devices and FUSE.
#
#   bash run.sh [--v3] WORK [TRIALS]
#   bash run.sh [--v3] --order [TRIALS]    # Print the order of the runs, and do nothing.
#
# WORK is an existing empty directory on the disk to test. The rows go to WORK/matched.csv
# and WORK/mounts.csv, the file systems to WORK/mnt and their images to WORK/scratch. A run
# takes WORK for itself: it refuses a directory that has anything in it, and of two runs that
# start in one directory only one goes on. TRIALS is a number from 1 to 9999, or 6 if it is left
# out. Build first:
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

die() {
	printf 'run.sh: %s\n' "$*" >&2
	exit 1
}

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
			for build in $builds; do echo "$((t + 1)) ${paths[$k]} $build" || return; done
		done
	done
}
with_v3=
if [ "${1-}" = --v3 ]; then
	with_v3=yes
	shift
fi
usage="run.sh [--v3] WORK [TRIALS], or run.sh [--v3] --order [TRIALS]"
[ $# -ge 1 ] && [ $# -le 2 ] || die "expected $usage"
# The limit is far above any use. It keeps the list in memory and the arithmetic exact.
trials=${2-6}
[[ $trials =~ ^[1-9][0-9]{0,3}$ ]] || die "TRIALS is '$trials' and not a number from 1 to 9999. Expected $usage"
if [ "$1" = --order ]; then
	order "$trials" || die "cannot print the order"
	exit
fi

here=$(cd "$(dirname "$0")" && pwd)
own=${ASTRAFS_TARGET:-$here/../../../../target}/release
base=${ASTRAFS_BASE:+$ASTRAFS_BASE/release}
cpu=$base${MATCHED_CPU-}
matched=$own/examples/matched # The same for both builds.
bin=$own
[ -d "$1" ] || die "WORK: $1 is no directory. Expected $usage"
# $(...) drops every newline at the end, and a name can end with one. The dot, there only
# after a success, keeps them, and then goes together with the newline of realpath itself.
work=$(realpath -- "$1" && printf .) || die "WORK: cannot resolve $1"
work=${work%$'\n.'}
# A dot for each entry whatever its name is, with hidden files and dangling links.
entries() { find "$work" -mindepth 1 -maxdepth 1 "$@" -printf .; }
found=$(entries) || die "WORK: cannot list $work"
[ -z "$found" ] || die "WORK: $work is not empty"

# The whole schedule, before anything is written.
schedule=$(order "$trials") || die "cannot make the order of the runs"
mapfile -t runs <<< "$schedule"
each=5
[ -z "$with_v3" ] || each=$((each + 1))
[ -z "${ASTRAFS_BASE-}" ] || each=$((each + 3))
[ ${#runs[@]} -eq $((trials * each)) ] || die "the order has ${#runs[@]} runs and not $trials times $each"

# Whether ASTRAFS_V3_BIN is what it has to be: built in a clean checkout of the pinned
# revision, no copy of the program under test, and a maker of v3 images. A checkout that has
# moved after the build is not noticed by the first, but by the last if it lost v3.
v3_revision=f8af307d37038dbf377583c4e2ee0487c0fe2b6a
v3=${ASTRAFS_V3_BIN-}
# Each command has to succeed, and only then its text counts: a failed one can print
# nothing, or something that looks right.
#
# The pinned program reads the image, and its report has the incremental catalog.
is_v3() {
	local report
	report=$("$v3" inspect "$1" 2> /dev/null) || return
	grep -qE '^catalog=Incremental( |$)' <<< "$report"
}
check_v3() {
	local dir found changes same=0 probe made=
	[ -n "$v3" ] || die "--v3 needs ASTRAFS_V3_BIN, a build of $v3_revision"
	[ -f "$v3" ] && [ -x "$v3" ] || die "ASTRAFS_V3_BIN: $v3 is no program"
	# As for WORK. The path is absolute, so its directory needs no command.
	v3=$(realpath -- "$v3" && printf .) || die "ASTRAFS_V3_BIN: cannot resolve $v3"
	v3=${v3%$'\n.'}
	dir=${v3%/*}
	dir=${dir:-/}
	found=$(git -C "$dir" -c safe.directory='*' rev-parse HEAD 2> /dev/null) ||
		die "ASTRAFS_V3_BIN: $v3 is not in a checkout of $v3_revision"
	[ "$found" = $v3_revision ] ||
		die "ASTRAFS_V3_BIN: the checkout of $v3 is at $found and not at $v3_revision"
	changes=$(git -C "$dir" -c safe.directory='*' status --porcelain --untracked-files=no) ||
		die "ASTRAFS_V3_BIN: git cannot tell whether the checkout of $v3 has changes"
	[ -z "$changes" ] || die "ASTRAFS_V3_BIN: the checkout of $v3 has changes"
	# ASTRAFS_BASE can be that revision too, for its format 2. cmp says 1 for two different
	# files, and more if it could not compare them.
	cmp -s "$v3" "$own/astrafs" || same=$?
	case $same in
	0) die "ASTRAFS_V3_BIN is the program under test" ;;
	1) ;;
	*) die "ASTRAFS_V3_BIN: cannot compare $v3 with $own/astrafs" ;;
	esac
	digest=$(sha256sum < "$v3") || die "ASTRAFS_V3_BIN: cannot hash $v3"
	digest=${digest%% *}
	[[ $digest =~ ^[0-9a-f]{64}$ ]] || die "ASTRAFS_V3_BIN: no SHA-256 of $v3"
	probe=$(mktemp -d) || die "cannot make a directory for the probe of v3"
	! "$v3" format "$probe/image" 128 --incremental > /dev/null 2>&1 || ! is_v3 "$probe/image" || made=yes
	rm -rf "$probe"
	[ -n "$made" ] || die "ASTRAFS_V3_BIN: $v3 makes no v3 image"
}
[ -z "$with_v3" ] || check_v3

# The lock is the claim to WORK, and is held until the run ends. mkdir alone is none: the one of
# uutils says that it has made a directory that another run made at the same moment. What
# came after the look above and before the claim belongs to somebody else, too.
exec {claim}< "$work"
flock -n "$claim" || die "WORK: cannot take $work. Another run may have it"
mnt=$work/mnt
mkdir "$mnt" || die "WORK: cannot take $work. Another run may have it"
found=$(entries ! -name mnt) || die "WORK: cannot list $work"
if [ -n "$found" ]; then
	rmdir "$mnt"
	die "WORK: $work is not empty"
fi
blocks=262144 # 1 GiB for all
scratch=$work/scratch
mkdir -m 700 "$scratch"
image=$scratch/image # Of this run alone, so it can go before the next one is made.
set -o noclobber
[ -z "$with_v3" ] ||
	echo "revision=$v3_revision sha256=$digest" > "$work/v3.txt"
echo "path,trial,workload,n,elapsed_ns,ops_s,p50_ns,p99_ns${cpu:+,processor_ns,user_ns}" > "$work/matched.csv"
echo "path,trial,mount_ns,unmount_ns,written_bytes,peak_kib" > "$work/mounts.csv"
set +o noclobber

# Leave no mount behind after an error.
pid= loop=
trap '[ -z "$pid$loop" ] || stop' EXIT

now() { date +%s%N; }

# Drop the cached pages of one file, and nothing else of the host.
evict() { sync "$1"; dd if="$1" iflag=nocache count=0 status=none; }

# Only after the unmount of the image before. If that fails, the run ends and leaves all.
format() {
	rm -f "$image"
	case $1 in
	v3) "$v3" format "$image" $blocks --incremental > /dev/null ;;
	format2) "$bin/astrafs" format "$image" $blocks --experimental-format2 ;;
	format2-digests) "$bin/astrafs" format "$image" $blocks --experimental-format2 --experimental-digests ;;
	format2-data-check) "$bin/astrafs" format "$image" $blocks --experimental-format2 --experimental-data-check ;;
	ext4 | xfs)
		truncate -s $((blocks * 4096)) "$image"
		if [ "$1" = ext4 ]; then
			mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$image"
		else
			mkfs.xfs -q -f "$image"
		fi
		;;
	esac > /dev/null 2>&1
	identify "$1"
}

# No mount of v3 without an image that is v3. Not in the time that a trial takes.
identify() { [ "$1" != v3 ] || is_v3 "$image" || die "the image of v3 is none"; }

# Mounts, and sets pid or loop.
start() {
	pid= loop=
	case $1 in
	ext4 | xfs)
		loop=$(losetup -f --show "$image")
		before=$(sectors)
		mount -o noatime "$loop" "$mnt"
		return
		;;
	v3) "$v3" mount "$image" "$mnt" & ;;
	*) "$bin/astrafs" mount "$image" "$mnt" --experimental-format2 2> /dev/null & ;;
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
	ext4) e2fsck -fn "$image" > /dev/null 2>&1 ;;
	xfs) xfs_repair -n "$image" > /dev/null 2>&1 ;;
	v3) "$v3" check "$image" > /dev/null ;;
	*) "$bin/astrafs" check "$image" > /dev/null ;;
	esac
}

# The arguments are the label, the trial and the path without its build.
trial() {
	local path=$3 number=$2 t0 t1 t2 t3 bytes peak=
	format "$path"
	start "$path"
	"$matched" prepare "$mnt"
	stop
	identify "$path"
	evict "$image"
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
