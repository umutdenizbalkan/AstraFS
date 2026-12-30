# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan
"""Costs of single calls on a new format 2 image. For doc/posix1.md. Not a test.

    python3 -I tools/posix1_costs.py ASTRAFS counts    device calls for each operation
    python3 -I tools/posix1_costs.py ASTRAFS times     microseconds for each operation

`counts` attaches strace to the server. ASTRAFS is a release binary of the build to
measure. The image and its mountpoint are in a new directory of the current one, which
goes at the end. Checkpoints and reclamation in the background count too.
"""
import os
import re
import signal
import subprocess
import sys
import tempfile
import time

BLOCK = b"x" * 4096
CALLS = "pread64,preadv,preadv2,pwrite64,pwritev,pwritev2,fdatasync,fsync"


def operations(fd):
    def create(i):
        os.close(os.open(f"c{i}", os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o644))

    return [
        ("create", create),
        ("4 KiB overwrite", lambda i: os.pwrite(fd, BLOCK, (i * 7 % 64) * 4096)),
        ("rename", lambda i: os.rename(f"c{i}", f"r{i}")),
        ("ftruncate, shorter and longer", lambda i: os.ftruncate(fd, 4096 * (64 - i % 2 * 32))),
        # The row above leaves 32 blocks. So this grows to 100, and then grows to 150 and
        # shrinks to 100 in turn, all in a hole: 101 of 200 calls grow, 751 of 1,500.
        ("ftruncate, alternating sparse resize",
         lambda i: os.ftruncate(fd, 4096 * (100 + i % 2 * 50))),
        ("unlink", lambda i: os.unlink(f"r{i}")),
        ("chmod", lambda i: os.chmod("data", 0o600 | i % 8)),
        ("fchmod", lambda i: os.fchmod(fd, 0o600 | i % 8)),
        ("chown", lambda i: os.chown("data", os.getuid(), os.getgid())),
        ("utimensat", lambda i: os.utime("data", ns=(i, i))),
        ("mkfifo", lambda i: os.mkfifo(f"p{i}")),
    ]


def counted(pid, output, run):
    tracer = subprocess.Popen(
        ["strace", "-f", "-qq", "-c", "-e", "trace=" + CALLS, "-o", output, "-p", str(pid)],
        stderr=subprocess.DEVNULL, cwd="/")
    try:
        time.sleep(0.5)
        run()
        time.sleep(0.3)
    finally:
        tracer.send_signal(signal.SIGINT)
        tracer.wait()
    sums = {"read": 0, "write": 0, "sync": 0}
    for line in open(output):
        fields = line.split()
        for kind in sums:
            if fields and re.fullmatch(r"[a-z]*" + kind + r"[v264]*", fields[-1]):
                sums[kind] += int(fields[3])
    return sums


def measure(server, what, scratch):
    number = 200 if what == "counts" else 1500
    fd = os.open("data", os.O_CREAT | os.O_RDWR, 0o644)
    for i in range(64):
        os.pwrite(fd, BLOCK, i * 4096)
    for name, call in operations(fd):
        spent = []

        def run():
            for i in range(number):
                start = time.perf_counter_ns()
                call(i)
                spent.append(time.perf_counter_ns() - start)

        try:
            if what == "counts":
                sums = counted(server.pid, os.path.join(scratch, "strace"), run)
                each = [f"{sums[k] / number:.2f}" for k in ("read", "write", "sync")]
            else:
                run()
                spent.sort()
                each = [f"{spent[number * p // 100] / 1000:.1f}" for p in (50, 95)]
            print(",".join([name, str(number), *each]), flush=True)
        except OSError as error:
            print(f"{name},{error.strerror}", flush=True)
    status = open(f"/proc/{server.pid}/status").read()
    print("peak memory in KiB," + re.search(r"VmHWM:\s+(\d+)", status)[1])
    os.close(fd)


def main():
    if len(sys.argv) != 3 or sys.argv[2] not in ("counts", "times"):
        sys.exit(__doc__)
    astrafs = os.path.abspath(sys.argv[1])
    option = "--experimental-format2"
    scratch = tempfile.mkdtemp(prefix="posix1-costs-", dir=os.getcwd())
    image, root = os.path.join(scratch, "image"), os.path.join(scratch, "root")
    os.mkdir(root)
    subprocess.run([astrafs, "format", image, "262144", option], check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    server = subprocess.Popen([astrafs, "mount", image, root, option],
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while not os.path.ismount(root):
        if server.poll() is not None:
            sys.exit("the mount failed")
        time.sleep(0.02)
    os.chdir(root)
    print("operation,calls," + ("reads,writes,flushes" if sys.argv[2] == "counts"
                                else "median us,95th percentile us"))
    try:
        measure(server, sys.argv[2], scratch)
    finally:
        os.chdir(scratch)
        # The kernel gives back the last file a moment after its close.
        for _ in range(50):
            if subprocess.run(["fusermount3", "-u", root], stderr=subprocess.DEVNULL).returncode == 0:
                break
            time.sleep(0.1)
        else:
            sys.exit(f"still mounted: {root}")
        server.wait()
    # Only what this run made, and nothing if it is still mounted.
    if not os.path.ismount(root):
        for name in ("image", "strace"):
            if os.path.exists(name):
                os.remove(name)
        os.rmdir(root)
        os.rmdir(scratch)


main()
