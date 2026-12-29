# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan

"""Results summarizer for the AstraFS fstests harness. Test-only.

    python3 -I summarize.py xunit REPORT TEST
        Print "VERDICT<TAB>REASON" for TEST from one fstests xunit report.
        VERDICT is pass, fail or notrun.

    python3 -I summarize.py merge ASTRAFS_CSV EXT4_CSV EVIDENCE OUT_CSV
        Join the AstraFS run with the ext4 control, classify every
        non-pass by likely cause and write one row per test. EVIDENCE is
        the AstraFS shard directory tree with each test's saved output.
        With FSTESTS_DIR set, paths inside that tree are written relative
        to it.

    python3 -I summarize.py table OUT_CSV
        Print the Markdown summary tables for doc/fstests1.md.

    python3 -I summarize.py compare BEFORE_CSV AFTER_CSV
        Print how the outcome of each test changed between two merged
        files, for doc/format2-mount.md.
"""

import collections
import csv
import os
import re
import sys
import xml.etree.ElementTree as ET
from pathlib import Path


def local(text):
    """Write paths inside the fstests tree relative to it."""
    tree = os.environ.get("FSTESTS_DIR", "").rstrip("/")
    return text.replace(tree + "/", "") if tree else text


def one_line(text, limit=160):
    text = local(" ".join((text or "").split()))
    # Drop the local path in "- output mismatch (see /path/NNN.out.bad)".
    text = re.sub(r"\s*\(see /[^)]*\)", "", text)
    text = re.sub(r"^- ", "", text)
    return text if len(text) <= limit else text[: limit - 3] + "..."


def xunit(report, test):
    try:
        root = ET.parse(report).getroot()
    except (OSError, ET.ParseError) as err:
        return "fail", f"no xunit report: {err.__class__.__name__}"
    for case in root.iter("testcase"):
        if case.get("name") != test:
            continue
        skipped = case.find("skipped")
        if skipped is not None:
            return "notrun", one_line(skipped.get("message"))
        for tag in ("failure", "error"):
            node = case.find(tag)
            if node is not None:
                return "fail", one_line(node.get("message") or tag)
        return "pass", ""
    return "fail", "test missing from xunit report"


# Classes for non-pass results. Each maps to the milestone that should fix
# it. "fstests FUSE limits" extends the requested list: fstests refuses these
# tests for FSTYP=fuse or for an image file in place of a block device, so
# no AstraFS code ran.
POSIX1 = ("missing POSIX metadata", "POSIX1")
POSIX2 = ("xattrs, ACLs or quotas", "POSIX2")
META2 = ("fixed capacity limits", "META2")
FUSE = ("fstests FUSE limits", "KERNEL1")
ENVIRONMENT = ("environment", "environment")


def unsupported(milestone):
    return ("unsupported operations", milestone)


# Not run: matched against fstests' reason, in order.
NOTRUN = [
    # Missing tools or a harness setting: the ext4 control shows the same.
    (r"utility required|not found|not installed|not built|dmsetup|"
     r"device.mapper|xfs_io .*support is missing|xfs_io \w+ doesn't support|"
     r"device too small|debugfs|cgroup2|need fio|setdeleg", ENVIRONMENT),
    (r"[Rr]eflink|[Dd]edupe", unsupported("not planned")),
    (r"falloc|fpunch|fzero|fcollapse|finsert|funshare|fiemap|O_TMPFILE",
     unsupported("META2")),
    (r"[Ss]ymlink|chmod|chown|chattr|lsattr|relatime|mknod|utimes failed|"
     r"creation time", POSIX1),
    (r"attr namespace|ACL|quota", POSIX2),
    (r"encrypt|inlinecrypt|verity|defragmentation|delayed allocation|"
     r"512 byte dio|casefold|swapext", unsupported("not planned")),
    (r"FITRIM|FSTRIM|swapfile|write atomic|label failed", unsupported("KERNEL1")),
    (r"does not support shutdown|does not support freezing|shutdown failed|"
     r"fixed number of inodes|"
     r"valid block disk|local device|_scratch_mkfs_sized|LOGWRITES_DEV|"
     r"SCRATCH_LOGDEV|dax|block size|sector size|unrestricted byte streams|"
     r"idmapped mounts|duplicate fsid", FUSE),
]

# Failures: matched against the output diff first, then the full log.
FAIL = [
    (r"No space left on device|create file number \d+: 28", META2),
    (r"setting times|[cm]time not updated|[cm]time not update|"
     r"ctime: 0 -> 0|Timestamp wrapped|delta1|changing mode|update ctime|"
     r"change permissions", POSIX1),
    # The mount is always noexec with modes 0600 and 0700: executing a
    # file, or mmap with PROT_EXEC (xfs_io's default), returns EPERM.
    (r": Permission denied|mmap: Operation not permitted", POSIX1),
    # Mount features no milestone tracks yet: read-only mounts, file
    # handles that survive a remount and a second mount of one image.
    (r"unsupported option ro", unsupported("untracked")),
    (r"returned 116", unsupported("untracked")),
    (r"is already mounted", unsupported("untracked")),
    (r"cannot modify limit", ENVIRONMENT),
]


# Format 2 stores owners, modes and times since POSIX1, so there these reasons mean
# something else. Tried before the rules above, for rows of the mode format2.
RESTRICTED = ("mount restrictions", "kept")
NOTRUN_FORMAT2 = [
    (r"chattr|lsattr", ("inode flags", "untracked")),
    (r"relatime", RESTRICTED),
    (r"timestamp bounds", FUSE),
]
FAIL_FORMAT2 = [
    (r"unsupported option ro", unsupported("untracked")),
    (r"(?:regu|symb|dire|tree|none|char)/\w+ +-> Operation not supported",
     unsupported("untracked")),
]
# These say that something was refused or did not move, and not why. A restriction of the
# mount, a defect and a different setup look the same. Without a review of the test the
# class is provisional. The rules of FAIL must not claim them either.
PROVISIONAL = ("not reviewed", "provisional")
AMBIGUOUS_FORMAT2 = [
    (r"mmap: Operation not permitted|Permission denied|user/group.*FAIL|"
     r"returns -1|delta1|returned 116", PROVISIONAL),
]
# Failures of the mode format2 that were held against the test, one by one: what the test
# needs, and what its output has to say. With another output the review does not count. It
# covers the first obstacle of a test and not whether the test would pass without it.
# See doc/posix1.md#what-fails-now.
HANDLES = unsupported("untracked")
MMAP = "xfs_io mmap asks for PROT_EXEC, and the mount is noexec. ext4 with noexec gives the same output"
NODEV = "opens a device node, and the mount is nodev. ext4 with nodev gives the same output"
EVICTED = ("the test drops all caches within one mount, so the kernel has no inode for the "
           "handle and cannot ask for it. No remount")
REMOUNTED = ("the test remounts, so the kernel has no inode for the handle and cannot ask "
             "for it. It drops the caches too")
REVIEWED_FORMAT2 = {
    "generic/%03d" % number: (cls, pattern, reason) for number, cls, pattern, reason in [
        (80, RESTRICTED, r"mmap: Operation not permitted", MMAP),
        (87, RESTRICTED, r"user/group.*FAIL",
         "fs_perms sets times as user 99 or 100. strace: EACCES"),
        (88, RESTRICTED, r"returns -1",
         "t_access_root calls access as user 500. strace: EACCES"),
        (120, RESTRICTED, r"lstat64: Permission denied",
         "runs a program from the mount, which is noexec. ext4 with noexec gives the same output"),
        (125, RESTRICTED, r"open failed: Permission denied", "ftrunc runs as fsgqa"),
        (126, RESTRICTED, r"user/group.*FAIL",
         "fs_perms works as users 12, 99 and 200. strace: EACCES. Three cases run a program too"),
        (141, RESTRICTED, r"mmap: Operation not permitted", MMAP),
        (184, RESTRICTED, r"null: Permission denied", NODEV),
        (192, RESTRICTED, r"delta1 has value of 0",
         "needs an access time that moves with a read, and the mount is noatime. fstests "
         "itself refuses the test on ext4 with noatime"),
        (193, RESTRICTED, r"cannot access .*Permission denied", "chown and chgrp run as fsgqa"),
        (215, RESTRICTED, r"mmap: Operation not permitted", MMAP),
        (314, RESTRICTED, r"cannot create directory .*Permission denied", "mkdir runs as fsgqa"),
        (317, RESTRICTED, r"cannot touch .*Permission denied",
         "touch runs in a user namespace with the user of fsgqa"),
        (355, RESTRICTED, r"stat: Permission denied", "xfs_io writes as fsgqa"),
        (426, HANDLES, r"returned 116", EVICTED),
        (434, RESTRICTED, r"dev1: Permission denied", NODEV),
        (446, RESTRICTED, r"mmap: Operation not permitted", MMAP),
        (467, HANDLES, r"returned 116", EVICTED),
        (477, HANDLES, r"returned 116", REMOUNTED),
        (597, RESTRICTED, r"Permission denied", "cat and ln run as fsgqa"),
        (598, RESTRICTED, r"Permission denied", "xfs_io opens the files as fsgqa"),
        (680, RESTRICTED, r"open failed: Permission denied", "splice2pipe runs as fsgqa"),
        (684, RESTRICTED, r"stat: Permission denied", "xfs_io punches as fsgqa"),
        (696, RESTRICTED, r"setgid_create_umask - Permission denied",
         "vfstest creates a file as group 10000. Its second part needs the mount option "
         "noacl, which the helper refuses"),
        (756, HANDLES, r"returned 116", EVICTED),
        (777, HANDLES, r"returned 116", REMOUNTED),
    ]
}


# Failures whose saved output names no cause, classified by reproducing them.
REVIEWED = {
    "generic/074": (META2, "reproduced: fstest -F, a 512-byte pwrite into a "
                    "sparse file returned ENOSPC on an empty 8 GiB image"),
}


def folder(evidence, test):
    for shard in sorted(Path(evidence).glob("*")):
        path = shard / "tests" / test.replace("/", "-")
        if path.is_dir():
            return path
    return None


# check cannot lower its OOM score in this sandbox. Every check.log has it.
OOM_LINE = "echo: write error: Permission denied"


def text_of(path, patterns):
    if path is None:
        return ""
    parts = []
    for pattern in patterns:
        for item in sorted(path.glob(pattern)):
            try:
                text = item.read_text(errors="replace")
            except OSError:
                continue
            parts.extend(line for line in text.splitlines() if OOM_LINE not in line)
    return "\n".join(parts)


def first_match(rules, *texts):
    for text in texts:
        for pattern, cls in rules:
            found = re.search(r"[^\n]*(?:" + pattern + r")[^\n]*", text)
            if found:
                line = re.sub(r"/\S*/(tests/generic|test|scratch)\b", r"\1", found.group(0))
                return cls, one_line(line, 120)
    return None, ""


def classify(row, control, evidence):
    """Return (class, milestone, evidence) for one AstraFS result."""
    outcome = row["outcome"]
    if outcome == "pass":
        return "", "", ""
    if outcome in ("crash", "fsck damage"):
        detail = row["daemon_detail"] or f"fsck {row['fsck_test']}/{row['fsck_scratch']}"
        return outcome, "fix before FORMAT1", detail
    # A test that also fails on the ext4 control is an environment problem.
    # A test fstests did not run here keeps its own reason: no AstraFS code
    # ran, so the control cannot explain it.
    if (outcome in ("fail", "timeout") and control is not None
            and control["outcome"] not in ("pass", "notrun")):
        return (*ENVIRONMENT, f"ext4 control: {control['outcome']}")
    path = folder(evidence, row["test"])
    is_format2 = row.get("mode") == "format2"
    if outcome == "notrun":
        rules = (NOTRUN_FORMAT2 if is_format2 else []) + NOTRUN
        cls, line = first_match(rules, row["reason"])
    elif outcome == "timeout":
        # Each write-through request commits; see doc/fstests1.md#timeouts.
        return "slow synchronous writes", "untracked", row["reason"]
    elif row["test"] in REVIEWED:
        cls, line = REVIEWED[row["test"]]
    else:
        texts = (text_of(path, ["*.out.bad", "check.log"]), text_of(path, ["*.full"]))
        cls, line = None, ""
        if is_format2 and row["test"] in REVIEWED_FORMAT2:
            reviewed, pattern, why = REVIEWED_FORMAT2[row["test"]]
            cls, line = first_match([(pattern, reviewed)], *texts)
            line = f"{line} | {why}"
        if cls is None:
            rules = FAIL_FORMAT2 + AMBIGUOUS_FORMAT2 if is_format2 else []
            cls, line = first_match(rules + FAIL, *texts)
    if cls is None:
        return "unknown", "unknown", row["reason"]
    return (*cls, line)


def read(path):
    with open(path, newline="") as handle:
        return list(csv.DictReader(handle))


FIELDS = [
    "test", "outcome", "fstests", "reason", "seconds", "daemon",
    "daemon_detail", "fsck_test", "fsck_scratch", "unmount",
    "ext4_outcome", "ext4_reason", "class", "milestone", "evidence",
]


def merge(astrafs_csv, ext4_csv, evidence, out_csv):
    control = {row["test"]: row for row in read(ext4_csv)}
    rows = sorted(read(astrafs_csv), key=lambda r: r["test"])
    with open(out_csv, "w", newline="") as handle:
        writer = csv.DictWriter(handle, FIELDS, lineterminator="\n")
        writer.writeheader()
        for row in rows:
            row = {k: local(v) for k, v in row.items()}
            ctl = control.get(row["test"])
            ctl = {k: local(v) for k, v in ctl.items()} if ctl else None
            cls, milestone, why = classify(row, ctl, evidence)
            writer.writerow({
                **{k: row[k] for k in FIELDS[:10]},
                "ext4_outcome": ctl["outcome"] if ctl else "missing",
                "ext4_reason": ctl["reason"] if ctl else "",
                "class": cls,
                "milestone": milestone,
                "evidence": why,
            })


def table(out_csv):
    rows = read(out_csv)
    label = {"notrun": "not run"}
    outcomes = ["pass", "fail", "notrun", "timeout", "crash", "fsck damage"]
    counts = collections.Counter(r["outcome"] for r in rows)
    ext4 = collections.Counter(r["ext4_outcome"] for r in rows)
    print("| Outcome | AstraFS | ext4 control |")
    print("| --- | ---: | ---: |")
    for outcome in outcomes:
        print(f"| {label.get(outcome, outcome)} | {counts[outcome]} | {ext4[outcome]} |")
    print(f"| total | {len(rows)} | {sum(ext4.values())} |")
    print()
    pairs = collections.Counter((r["outcome"], r["ext4_outcome"]) for r in rows)
    print("| AstraFS | ext4 control | Tests |")
    print("| --- | --- | ---: |")
    for (a, e), n in sorted(pairs.items(), key=lambda kv: (-kv[1], kv[0])):
        print(f"| {label.get(a, a)} | {label.get(e, e)} | {n} |")
    print()
    classes = collections.Counter((r["class"], r["milestone"])
                                  for r in rows if r["outcome"] != "pass")
    print("| Likely cause | Milestone | Fail | Not run | Timeout | Crash | fsck damage |")
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: |")
    for (cls, milestone), total in sorted(classes.items(), key=lambda kv: (-kv[1], kv[0])):
        sub = collections.Counter(r["outcome"] for r in rows
                                  if (r["class"], r["milestone"]) == (cls, milestone))
        print(f"| {cls} | {milestone} | {sub['fail']} | {sub['notrun']} | "
              f"{sub['timeout']} | {sub['crash']} | {sub['fsck damage']} |")
    print(f"| total | | {counts['fail']} | {counts['notrun']} | {counts['timeout']} | "
          f"{counts['crash']} | {counts['fsck damage']} |")


def compare(before_csv, after_csv):
    before = {row["test"]: row for row in read(before_csv)}
    after = {row["test"]: row for row in read(after_csv)}
    if before.keys() != after.keys():
        sys.exit("the two files list different tests")
    changes = collections.defaultdict(list)
    for test, row in after.items():
        changes[before[test]["outcome"], row["outcome"]].append(test)
    print("| Before | After | Tests |")
    print("| --- | --- | ---: |")
    for (old, new), tests in sorted(changes.items(), key=lambda kv: -len(kv[1])):
        print(f"| {old} | {new} | {len(tests)} |")
    print()
    print("| Test | Before | After | Likely cause before | Likely cause after | Evidence |")
    print("| --- | --- | --- | --- | --- | --- |")
    for (old, new), tests in sorted(changes.items()):
        for test in tests if old != new else []:
            a, b = before[test], after[test]
            print(f"| {test} | {old} | {new} | {a['class']} {a['milestone']} | "
                  f"{b['class']} {b['milestone']} | {b['evidence']} |")


def main(argv):
    if len(argv) == 4 and argv[1] == "xunit":
        verdict, reason = xunit(argv[2], argv[3])
        print(f"{verdict}\t{reason}")
    elif len(argv) == 6 and argv[1] == "merge":
        merge(*argv[2:])
    elif len(argv) == 3 and argv[1] == "table":
        table(argv[2])
    elif len(argv) == 4 and argv[1] == "compare":
        compare(*argv[2:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
