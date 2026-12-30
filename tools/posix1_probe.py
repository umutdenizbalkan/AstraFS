# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan
"""What an application sees of owners, modes, times and file types, one line per case.

    python3 -I tools/posix1_probe.py DIRECTORY

DIRECTORY has to be new and empty, on a mount of its own or on a local file system for
reference. A case that fails prints the error. For doc/posix1.md. Not a test.
"""
import errno
import os
import socket
import stat
import sys
import time

SECOND = 10**9
ME = (os.getuid(), os.getgid())


def shown(path, follow=False):
    s = os.stat(path, follow_symlinks=follow)
    device = f"{os.major(s.st_rdev)},{os.minor(s.st_rdev)}"
    return f"{s.st_mode:o} {s.st_uid}:{s.st_gid} links={s.st_nlink} size={s.st_size} device={device}"


def make(path, mode=0o666):
    os.close(os.open(path, os.O_CREAT | os.O_WRONLY | os.O_EXCL, mode))


def create(umask):
    os.umask(umask)
    kinds = [("file", 0o666), ("program", 0o777), ("closed", 0)]
    for kind, mode in kinds:
        make(f"{kind}{umask:o}", mode)
    os.mkdir(f"directory{umask:o}", 0o777)
    os.umask(0o022)
    names = [kind for kind, _ in kinds] + ["directory"]
    return " | ".join(shown(f"{kind}{umask:o}") for kind in names)


def after(path, change):
    change(path)
    return shown(path)


def times(atime, mtime):
    os.utime("file22", ns=(atime, mtime))
    s = os.stat("file22")
    return s.st_atime_ns, s.st_mtime_ns


def equal_size():
    fd = os.open("file22", os.O_RDWR)
    os.write(fd, b"x" * 5000)
    before = os.fstat(fd).st_mtime_ns
    time.sleep(0.02)
    os.ftruncate(fd, 5000)
    moved = os.fstat(fd).st_mtime_ns != before
    os.close(fd)
    return "mtime moved" if moved else "mtime stayed"


def set_id(change):
    make("setid")
    os.chmod("setid", 0o6755)
    try:
        return after("setid", change)
    finally:
        os.unlink("setid")


def append(path):
    with open(path, "ab") as file:
        file.write(b"1")


def set_group():
    os.mkdir("shared")
    os.chown("shared", -1, os.getgroups()[-1] if ME[0] else 4242)
    os.chmod("shared", 0o2775)
    make("shared/file")
    os.mkdir("shared/directory")
    return " | ".join(map(shown, ["shared", "shared/file", "shared/directory"]))


def other_name():
    os.link("file22", "link")
    os.chmod("link", 0o600)
    return shown("file22")


def unnamed():
    make("gone")
    fd = os.open("gone", os.O_RDWR)
    os.unlink("gone")
    os.fchmod(fd, 0o604)
    os.utime(fd, ns=(5, 6))
    s = os.fstat(fd)
    os.close(fd)
    return f"{s.st_mode:o} links={s.st_nlink} mtime={s.st_mtime_ns}"


def bind():
    server = socket.socket(socket.AF_UNIX)
    server.bind("socket")
    server.listen(1)
    client = socket.socket(socket.AF_UNIX)
    client.connect("socket")
    client.send(b"hi")
    return server.accept()[0].recv(2).decode(), shown("socket")


def link_times():
    os.symlink("nowhere", "symlink")
    os.utime("symlink", ns=(7, 8), follow_symlinks=False)
    return shown("symlink"), os.lstat("symlink").st_mtime_ns


def types():
    letters = {stat.S_IFDIR: "d", stat.S_IFLNK: "l", stat.S_IFREG: "-"}
    entries = sorted(os.scandir("."), key=lambda e: e.name)
    kinds = [(e.name, stat.S_IFMT(e.stat(follow_symlinks=False).st_mode)) for e in entries]
    return " ".join(f"{name}:{letters.get(kind, oct(kind))}" for name, kind in kinds)


def main():
    if len(sys.argv) != 2 or os.listdir(sys.argv[1]):
        sys.exit(__doc__)
    os.chdir(sys.argv[1])
    os.umask(0o022)
    largest = 2**63 - 1
    cases = [
        ("root", lambda: shown(".")),
        *((f"create with umask {u:04o}", lambda u=u: create(u)) for u in (0o022, 0o027, 0o077)),
        ("chmod 0640", lambda: after("file22", lambda p: os.chmod(p, 0o640))),
        ("chown to the same", lambda: after("file22", lambda p: os.chown(p, *ME))),
        ("chown -1 -1", lambda: after("file22", lambda p: os.chown(p, -1, -1))),
        ("chown to somebody else", lambda: after("file22", lambda p: os.chown(p, 12345, 54321))),
        ("nanoseconds", lambda: times(123456789 * SECOND + 987654321, 1)),
        ("epoch", lambda: times(0, 0)),
        ("before 1970", lambda: times(-SECOND // 2, -3 * SECOND // 2)),
        ("year 2100", lambda: times(4102444800 * SECOND + 7, 4102444800 * SECOND + 8)),
        ("largest of 64-bit nanoseconds", lambda: times(largest, largest)),
        ("now", lambda: os.utime("file22") or "ok"),
        ("ftruncate to the same size", equal_size),
        ("set-ID bits, write", lambda: set_id(append)),
        ("set-ID bits, truncate", lambda: set_id(lambda p: os.truncate(p, 10))),
        ("set-ID bits, chown", lambda: set_id(lambda p: os.chown(p, *ME))),
        ("set-group-ID directory", set_group),
        ("chmod by another name", other_name),
        ("changes after unlink", unnamed),
        ("mkfifo", lambda: after("fifo", lambda p: os.mkfifo(p, 0o640))),
        ("mknod of a file", lambda: after("node", lambda p: os.mknod(p, 0o100640))),
        ("character device 5,1",
         lambda: after("char", lambda p: os.mknod(p, 0o020640, os.makedev(5, 1)))),
        ("block device 4095,1048575",
         lambda: after("block", lambda p: os.mknod(p, 0o060640, os.makedev(4095, 1048575)))),
        ("socket", bind),
        ("times of a dangling symlink", link_times),
        ("types", types),
    ]
    print(f"{'user, group':30} {ME[0]} {ME[1]}")
    for name, case in cases:
        try:
            result = case()
        except OSError as error:
            result = errno.errorcode.get(error.errno, error.errno)
        print(f"{name:30} {result}")


main()
