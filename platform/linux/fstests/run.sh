# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan

# fstests runner for the AstraFS FUSE mount and its ext4 control.
# Test-only: needs root, /dev/fuse and loop devices. Run it with bash:
#
#   bash run.sh setup                  build the shim, install the helper
#   bash run.sh list [GROUP]           generic tests in GROUP (default auto)
#   bash run.sh run MODE SHARDS LIST   run LIST in parallel shards
#   bash run.sh serial MODE LIST       run LIST alone, after the shards
#   bash run.sh teardown               remove the helper, restore core_pattern
#
# MODE is astrafs (version 3), format2 or ext4. For FSTYP=fuse, fstests never formats a device,
# so every test gets fresh TEST and SCRATCH filesystems here, runs alone
# under a timeout, and is unmounted and checked with fsck -n afterwards.
# Each shard runs in a private mount namespace, as check-parallel does.
#
# Environment:
#   FSTESTS_DIR      built fstests tree (required)
#   FSTESTS_WORK     work directory (default /var/tmp/astrafs-fstests)
#   FSTESTS_TIMEOUT  seconds per test (default 900)
#   FSTESTS_BLOCKS   4 KiB blocks per TEST and SCRATCH image or loop file
#                    (default 2097152, 8 GiB)
#   ASTRAFS_BIN, ASTRAFS_FSCK  release binaries (default target/release)

set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../../.." && pwd)
work=${FSTESTS_WORK:-/var/tmp/astrafs-fstests}
timeout_s=${FSTESTS_TIMEOUT:-900}
blocks=${FSTESTS_BLOCKS:-2097152}
export ASTRAFS_BIN=${ASTRAFS_BIN:-$repo/target/release/astrafs}
export ASTRAFS_FSCK=${ASTRAFS_FSCK:-$repo/target/release/astrafs-fsck}
export ASTRAFS_FSTESTS_SHIM=$work/mount-source.so
helper=/sbin/mount.fuse.astrafs
header=mode,shard,test,outcome,fstests,reason,seconds,daemon,daemon_detail,fsck_test,fsck_scratch,unmount

die() {
	echo "run.sh: $*" >&2
	exit 1
}

need_fstests() {
	[ -n "${FSTESTS_DIR:-}" ] && [ -x "$FSTESTS_DIR/check" ] ||
		die "set FSTESTS_DIR to a built fstests tree"
	FSTESTS_DIR=$(cd "$FSTESTS_DIR" && pwd)
}

setup() {
	[ "$(id -u)" -eq 0 ] || die "run as root"
	[ -c /dev/fuse ] || die "/dev/fuse is missing"
	[ -x "$ASTRAFS_BIN" ] && [ -x "$ASTRAFS_FSCK" ] ||
		die "build with: cargo build --release --locked -p astrafs-linux --bins"
	mkdir -p "$work/cores"
	gcc -Wall -Wextra -Werror -O2 -shared -fPIC \
		-o "$ASTRAFS_FSTESTS_SHIM" "$here/mount-source.c" -ldl ||
		die "cannot build the mount-source shim"
	# Keep the original core pattern so teardown can restore it, and never
	# save another work directory's pattern as the original.
	case $(cat /proc/sys/kernel/core_pattern) in
	"$work/cores/core.%e.%p.%t") ;;
	*/cores/core.%e.%p.%t)
		die "core dumps go to another work directory; run teardown with its FSTESTS_WORK first"
		;;
	esac
	install -m 755 "$here/mount.fuse.astrafs" "$helper"
	[ -f "$work/core_pattern.orig" ] ||
		cat /proc/sys/kernel/core_pattern > "$work/core_pattern.orig"
	echo "$work/cores/core.%e.%p.%t" > /proc/sys/kernel/core_pattern
	echo "installed $helper and $ASTRAFS_FSTESTS_SHIM; cores go to $work/cores"
}

teardown() {
	rm -f "$helper"
	if [ -f "$work/core_pattern.orig" ]; then
		cat "$work/core_pattern.orig" > /proc/sys/kernel/core_pattern
		rm -f "$work/core_pattern.orig"
	fi
}

list() {
	need_fstests
	awk -v g="${1:-auto}" '!/^#/ { for (i = 2; i <= NF; i++) if ($i == g) { print "generic/" $1; break } }' \
		"$FSTESTS_DIR/tests/generic/group.list"
}

# Mounts below the shard directory, deepest first.
shard_mounts() {
	awk -v d="$1/" 'index($5, d) == 1 { print length($5), $5 }' /proc/self/mountinfo |
		sort -rn | cut -d' ' -f2-
}

# Unmount everything below the shard. A mount whose daemon died answers
# ENOTCONN; that is crash evidence, and fusermount3 -uz recovers it.
unmount_all() {
	local dir=$1 target how=clean
	for target in $(shard_mounts "$dir"); do
		if stat "$target" 2>&1 | grep -q "Transport endpoint is not connected"; then
			echo "stale mount $target" >> "$dir/current/teardown.log"
			fusermount3 -uz "$target" 2>> "$dir/current/teardown.log" ||
				umount -l "$target" 2>> "$dir/current/teardown.log"
			how=stale
			continue
		fi
		umount "$target" 2>> "$dir/current/teardown.log" && continue
		fuser -km "$target" >> "$dir/current/teardown.log" 2>&1
		sleep 1
		umount "$target" 2>> "$dir/current/teardown.log" && { [ $how = clean ] && how=busy; continue; }
		echo "lazy unmount $target" >> "$dir/current/teardown.log"
		fusermount3 -uz "$target" 2>> "$dir/current/teardown.log" ||
			umount -l "$target" 2>> "$dir/current/teardown.log"
		[ $how = stale ] || how=lazy
	done
	echo $how
}

# Wait for every daemon of this test to exit. A daemon still running
# after its unmount is hung: abort it for a core dump, then kill it.
reap_daemons() {
	local logs=$1 pidfile pid hung=
	for pidfile in "$logs"/*.pid; do
		[ -e "$pidfile" ] || continue
		pid=$(cat "$pidfile")
		for _ in $(seq 600); do
			kill -0 "$pid" 2>/dev/null || break
			sleep 0.1
		done
		if kill -0 "$pid" 2>/dev/null; then
			hung="$hung $(basename "$pidfile" .pid)"
			pkill -ABRT -P "$pid"
			sleep 5
			pkill -KILL -P "$pid"
			kill -KILL "$pid" 2>/dev/null
		fi
	done
	echo "$hung"
}

# Summarize daemon runs: ok, or crash with the evidence.
daemon_verdict() {
	local logs=$1 hung=$2 stale=$3 detail= f run what rc
	for f in "$logs"/*.events; do
		[ -e "$f" ] || continue
		local img
		img=$(basename "$f" .events)
		declare -A ready=() exited=()
		while read -r run what rc; do
			case $what in
			ready) ready[$run]=1 ;;
			exit) exited[$run]=$rc ;;
			esac
		done < "$f"
		for run in "${!exited[@]}"; do
			rc=${exited[$run]}
			if [ "$rc" -ge 128 ]; then
				detail="$detail $img:signal$((rc - 128))"
			elif [ "$rc" -ne 0 ] && [ -n "${ready[$run]:-}" ]; then
				detail="$detail $img:exit$rc-after-mount"
			fi
		done
		unset ready exited
		if grep -q "panicked at" "$logs/$img.daemon.log" 2>/dev/null; then
			detail="$detail $img:panic"
		fi
	done
	for f in $hung; do detail="$detail $f:hung"; done
	[ "$stale" = stale ] && detail="$detail stale-mount"
	if [ -n "$detail" ]; then
		echo "crash;${detail# }"
	else
		echo "ok;"
	fi
}

fsck_one() {
	local mode=$1 target=$2 out=$3 rc
	case $mode in
	astrafs|format2)
		[ -f "$target" ] || { echo missing; return; }
		"$ASTRAFS_FSCK" -n "$target" > "$out" 2>&1
		;;
	ext4)
		# check wipes block-device scratch before each test. A test that
		# never formats it leaves no filesystem to check.
		if [ "$(blkid -p -s TYPE -o value "$target" 2>/dev/null)" != ext4 ]; then
			echo wiped
			return
		fi
		e2fsck -fn "$target" > "$out" 2>&1
		;;
	esac
	rc=$?
	case $rc in
	0) echo clean ;;
	*) echo "exit$rc" ;;
	esac
}

fresh_filesystems() {
	local mode=$1 dir=$2
	case $mode in
	astrafs|format2)
		local option=--incremental
		[ $mode = format2 ] && option=--experimental-format2
		rm -f "$dir/test.img" "$dir/scratch.img"
		"$ASTRAFS_BIN" format "$dir/test.img" "$blocks" $option > /dev/null &&
			"$ASTRAFS_BIN" format "$dir/scratch.img" "$blocks" $option > /dev/null
		;;
	ext4)
		mkfs.ext4 -F -q "$ASTRAFS_FSTESTS_TEST_LOOP" &&
			mkfs.ext4 -F -q "$ASTRAFS_FSTESTS_SCRATCH_LOOP"
		;;
	esac
}

run_test() {
	local mode=$1 index=$2 dir=$3 test=$4
	local name=${test//\//-} out start end rc verdict reason how hung daemon
	out=$dir/tests/$name
	rm -rf "$out" "$dir/current" "$dir/logs" "$dir/results"
	mkdir -p "$out" "$dir/current" "$dir/logs" "$dir/test" "$dir/scratch"
	fresh_filesystems "$mode" "$dir" > "$out/mkfs.log" 2>&1 || die "cannot format for $test"
	start=$(date +%s.%N)
	(cd "$FSTESTS_DIR" && exec timeout -k 30 "$timeout_s" ./check -R xunit "$test") \
		> "$out/check.log" 2>&1
	rc=$?
	end=$(date +%s.%N)
	if [ $rc -eq 124 ] || [ $rc -eq 137 ]; then
		verdict=timeout
		reason="no verdict within ${timeout_s}s"
	else
		IFS=$'\t' read -r verdict reason < <(python3 -I "$here/summarize.py" xunit \
			"$dir/results/result.xml" "$test")
	fi
	how=$(unmount_all "$dir")
	hung=$(reap_daemons "$dir/logs")
	daemon=$(daemon_verdict "$dir/logs" "$hung" "$how")
	# Keep the evidence: fstests output, daemon logs and any core dump.
	cp -a "$dir/results/$test".* "$out/" 2>/dev/null
	cp -a "$dir/logs/." "$out/" 2>/dev/null
	cp -a "$dir/current/." "$out/" 2>/dev/null
	local pid
	for pid in $(awk '$2 == "daemon" { print $3 }' "$dir"/logs/*.events 2>/dev/null); do
		mv "$work"/cores/core.*."$pid".* "$out/" 2>/dev/null
	done
	local ft fs
	if [ $mode != ext4 ]; then
		ft=$(fsck_one astrafs "$dir/test.img" "$out/fsck-test.log")
		fs=$(fsck_one astrafs "$dir/scratch.img" "$out/fsck-scratch.log")
	else
		ft=$(fsck_one ext4 "$ASTRAFS_FSTESTS_TEST_LOOP" "$out/fsck-test.log")
		fs=$(fsck_one ext4 "$ASTRAFS_FSTESTS_SCRATCH_LOOP" "$out/fsck-scratch.log")
	fi
	local outcome=$verdict
	case "$ft $fs" in
	*exit*) outcome="fsck damage" ;;
	esac
	[ "${daemon%%;*}" = crash ] && outcome=crash
	reason=${reason//\"/\'}
	printf '%s,%s,%s,%s,%s,"%s",%.1f,%s,"%s",%s,%s,%s\n' \
		"$mode" "$index" "$test" "$outcome" "$verdict" "$reason" \
		"$(echo "$end - $start" | bc)" "${daemon%%;*}" "${daemon#*;}" "$ft" "$fs" "$how" \
		>> "$dir/results.csv"
	echo "$mode $index $test: $outcome ($verdict) $(echo "$end - $start" | bc | cut -d. -f1)s"
}

# Runs inside a private mount namespace.
shard() {
	local mode=$1 index=$2 listfile=$3 dir test
	need_fstests
	dir=$work/$mode/$index
	mkdir -p "$dir/tests"
	[ -s "$dir/results.csv" ] || echo "$header" > "$dir/results.csv"
	export ASTRAFS_FSTESTS_MODE=$mode ASTRAFS_FSTESTS_SHARD=$dir
	export ASTRAFS_FSTESTS_LOGS=$dir/logs HOST_OPTIONS=$here/local.config
	if [ $mode = ext4 ]; then
		truncate -s $((blocks * 4096)) "$dir/test.loop" "$dir/scratch.loop"
		ASTRAFS_FSTESTS_TEST_LOOP=$(losetup -f --show "$dir/test.loop") || die "losetup failed"
		ASTRAFS_FSTESTS_SCRATCH_LOOP=$(losetup -f --show "$dir/scratch.loop") || die "losetup failed"
		export ASTRAFS_FSTESTS_TEST_LOOP ASTRAFS_FSTESTS_SCRATCH_LOOP
	fi
	while read -r test; do
		[ -n "$test" ] || continue
		# Resume: skip tests that already have a row.
		grep -q "^$mode,$index,$test," "$dir/results.csv" && continue
		run_test "$mode" "$index" "$dir" "$test"
	done < "$listfile"
	if [ $mode = ext4 ]; then
		losetup -d "$ASTRAFS_FSTESTS_TEST_LOOP" "$ASTRAFS_FSTESTS_SCRATCH_LOOP"
		rm -f "$dir/test.loop" "$dir/scratch.loop"
	fi
	rm -f "$dir/test.img" "$dir/scratch.img"
}

# Start shards named PREFIX0..PREFIX(N-1), wait, then merge every shard.
run() {
	local mode=$1 shards=$2 listfile=$3 prefix=${4:-s} i pids=()
	need_fstests
	case $mode in astrafs|format2|ext4) ;; *) die "MODE is astrafs, format2 or ext4" ;; esac
	[ -x "$helper" ] && [ -r "$ASTRAFS_FSTESTS_SHIM" ] || die "run setup first"
	listfile=$(cd "$(dirname "$listfile")" && pwd)/$(basename "$listfile")
	mkdir -p "$work/$mode"
	for ((i = 0; i < shards; i++)); do
		awk -v n="$shards" -v i="$i" '(NR - 1) % n == i' "$listfile" > "$work/$mode/list.$prefix$i"
		unshare --mount --propagation private \
			bash "${BASH_SOURCE[0]}" shard "$mode" "$prefix$i" "$work/$mode/list.$prefix$i" \
			>> "$work/$mode/$prefix$i.log" 2>&1 &
		pids+=($!)
	done
	wait "${pids[@]}"
	echo "$header" > "$work/$mode/results.csv"
	for i in "$work/$mode"/*/results.csv; do
		tail -n +2 "$i" >> "$work/$mode/results.csv"
	done
	echo "wrote $work/$mode/results.csv"
}

case ${1:-} in
setup) setup ;;
teardown) teardown ;;
list) list "${2:-auto}" ;;
run) [ $# -eq 4 ] || die "usage: run.sh run MODE SHARDS LIST"; run "$2" "$3" "$4" ;;
serial) [ $# -eq 3 ] || die "usage: run.sh serial MODE LIST"; run "$2" 1 "$3" serial ;;
shard) shard "$2" "$3" "$4" ;;
*) die "usage: run.sh setup | list [GROUP] | run MODE SHARDS LIST | serial MODE LIST | teardown" ;;
esac
