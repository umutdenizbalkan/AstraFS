#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan
"""Compile the core with the rustc command line of a kernel tree, and nothing else.

usage: run.py LINUX_TREE OUT_DIR

The tree has to be configured with CONFIG_RUST, CONFIG_SAMPLES_RUST and
CONFIG_SAMPLE_RUST_MINIMAL for x86-64, and samples/rust/rust_minimal.o has to be built.
The script takes the command of that sample from its .cmd file. It changes the edition, since
the kernel gives 2021 to every module and the core needs 2024, and the names of the files.
It prints what compiled, each frame over 2,000 bytes, and the largest sum of frames along
the direct calls of each probe. Indirect calls and the thunks of the kernel are not in it,
and a path that no input can take is. Nothing is linked into the kernel or loaded.
"""
import os
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
CORE = HERE.parents[1] / "core/src/lib.rs"


def command(tree):
    text = (tree / "samples/rust/.rust_minimal.o.cmd").read_text()
    line = next(x for x in text.splitlines() if x.startswith("savedcmd_") and "rustc" in x)
    line = line.split(":=", 1)[1].split("; ./tools")[0].replace("$(pound)", "#")
    line = re.sub(r"--extern \S+", "", line)
    line = re.sub(r"--out-dir \S+", "", line)
    line = re.sub(r"--emit=\S+", "", line)
    line = line.replace("--cfg MODULE", "").replace("-Zcrate-attr=no_std", "")
    return re.sub(r"\S*rust_minimal\.rs\s*$", "", line.replace(" -Dwarnings", "")).strip()


def compile(tree, base, edition, rest):
    line = base.replace("--edition=2021", f"--edition={edition}")
    env = dict(os.environ, RUSTC_BOOTSTRAP="1")
    done = subprocess.run(f"{line} {rest}", shell=True, cwd=tree, env=env, capture_output=True, text=True)
    errors = re.findall(r"^error.*", done.stderr, re.M)
    print(f"edition {edition}: exit {done.returncode}, {len(errors)} lines with an error")
    for text in sorted(set(errors))[:6]:
        print("   ", text)
    return done.returncode == 0


def functions(objects):
    """The frame of each function and the functions that it calls directly."""
    frame, calls = {}, {}
    for path in objects:
        text = subprocess.run(["objdump", "-dr", "--no-show-raw-insn", path], check=True, capture_output=True, text=True)
        name, count = None, 0
        for line in text.stdout.splitlines():
            if m := re.match(r"^[0-9a-f]+ <(.*)>:$", line):
                name, count = m[1], 0
                # The return address.
                frame[name], calls[name] = 8, set()
            elif name:
                count += 1
                if count < 60 and "\tpush " in line:
                    frame[name] += 8
                if m := re.search(r"\tsub +\$0x([0-9a-f]+),%rsp", line):
                    frame[name] += int(m[1], 16)
                if m := re.search(r"R_X86_64_(?:PLT32|PC32)\s+(\S+?)-0x4", line):
                    calls[name].add(m[1])
                if m := re.search(r"\t(?:call|jmp) +[0-9a-f]+ <(.*?)(?:\+.*)?>", line):
                    calls[name] |= {m[1]} - {name}
    return frame, calls


def deepest(frame, calls, name, above=()):
    if name in above:
        raise SystemExit(f"recursion in {name}")
    best = (0, ())
    for callee in calls[name]:
        if callee in frame:
            best = max(best, KNOWN.get(callee) or deepest(frame, calls, callee, (*above, name)))
    KNOWN[name] = (frame[name] + best[0], (name, *best[1]))
    return KNOWN[name]


def short(name):
    name = re.sub(r"\[[0-9a-f]+\]", "", name)
    name = re.sub(r"astrafs_core::|format2::|journal::|storage::|probe::Dev, |dyn Pages(, )?", "", name)
    return name[:90]


KNOWN = {}


def main():
    tree, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    base = command(tree)
    core = f"--crate-name astrafs_core --emit=metadata,obj,link --out-dir {out} {CORE}"
    print("The core as the kernel would build a module:")
    compile(tree, base, 2021, core)
    print("The core with its own edition:")
    if not compile(tree, base, 2024, core):
        sys.exit(1)
    print("The probe:")
    probe = f"-L {out} --extern astrafs_core --crate-name probe --emit=obj --out-dir {out} {HERE / 'probe.rs'}"
    if not compile(tree, base, 2024, probe):
        sys.exit(1)
    frame, calls = functions([out / "astrafs_core.o", out / "probe.o"])
    shown = subprocess.run(["c++filt"], input="\n".join(frame), capture_output=True, text=True).stdout.splitlines()
    shown = {n: short(s) for n, s in zip(frame, shown)}
    print("Frames over 2,000 bytes:")
    for name in sorted(frame, key=frame.get, reverse=True):
        if frame[name] > 2000:
            print(f"{frame[name]:7} {shown[name]}")
    print("The largest sum of each call:")
    for name in sorted(frame):
        if re.search(r"5probe\d*_?p_|probe.*p_[a-z]+$", name):
            total, path = deepest(frame, calls, name)
            print(f"{total:7} {shown[name]}: " + ", ".join(str(frame[f]) for f in path))
    undefined = subprocess.run(["nm", "-u", out / "astrafs_core.o", out / "probe.o"], capture_output=True, text=True).stdout
    panics = {x.split()[-1] for x in undefined.splitlines() if "panick" in x or "_fail" in x}
    print(f"{len(panics)} functions that panic are still referenced")


if __name__ == "__main__":
    main()
