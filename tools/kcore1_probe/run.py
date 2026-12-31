#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan
"""Compile the core with the rustc command line of a kernel tree, and nothing else.

usage: run.py [--namespace | --supplied] LINUX_TREE OUT_DIR

With --namespace it compiles namespace.rs in the place of probe.rs, with entries of its own, and with
--supplied supplied.rs.

The tree has to be configured with CONFIG_RUST, CONFIG_SAMPLES_RUST and
CONFIG_SAMPLE_RUST_MINIMAL for x86-64, and samples/rust/rust_minimal.o has to be built.
OUT_DIR must not exist or be empty, so that nothing in it can be older than this run.
The script takes the command of that sample from its .cmd file. It changes the edition, since
the kernel gives 2021 to every module and the core needs 2024, and the names of the files.
It prints what compiled, each frame over 2,048 bytes, and for each probe the largest sum of
frames along the calls and jumps that it can follow. Nothing is linked into the kernel or loaded.
OUT_DIR/commands.txt has the command of the sample and all that were made from it. The .log
files have what the compiler said, and the .d files each source and crate that it read.

The exit code is 0 only if the core and the probe compiled with edition 2024 and there is a
report for each entry of the chosen probe, partial or not. Whether the sums are small enough, or whether
the compiler accepts edition 2021, has no effect on it.

The sum is an estimate. "PARTIAL" says that something below the probe is not known: an indirect
call, a function outside of the two objects, recursion, or a frame that the script does not
understand. Then it is at least this much on the known edges, and never an upper bound. It can
also have a path that no input takes. test_run.py tests all this and needs no kernel tree.
"""
import bisect
import collections
import math
import os
import re
import shlex
import subprocess
import sys
import typing
from pathlib import Path

HERE = Path(__file__).resolve().parent
CORE = HERE.parents[1] / "core/src/lib.rs"


# The functions of probe.rs that need a report, those of namespace.rs, and those of supplied.rs.
ENTRIES = ("p_lookup", "p_start", "p_resume", "p_commit", "p_checkpoint", "p_recover", "p_create")
NAMESPACE = ("p_inode", "p_claims", "p_floor", "p_name", "p_list", "p_file", "p_mkdir", "p_link", "p_unlink", "p_rmdir",
             "p_rename", "p_unnamed", "p_attributes", "p_symlink", "p_plan", "p_memory")
SUPPLIED = ("p_notes", "p_work", "p_space", "p_name", "p_create", "p_link", "p_unlink", "p_rmdir", "p_rename", "p_unnamed",
            "p_attributes", "p_symlink")
PROBES = {"--namespace": ("namespace.rs", NAMESPACE), "--supplied": ("supplied.rs", SUPPLIED)}


def quote(path):
    return shlex.quote(str(path))


class Failed(Exception):
    """The run has no complete result, and why."""


def sample(tree):
    """The command that built the sample."""
    path = tree / "samples/rust/.rust_minimal.o.cmd"
    try:
        lines = path.read_text().splitlines()
    except OSError as e:
        raise Failed(f"no command of the sample. Build samples/rust/rust_minimal.o first: {e}") from e
    lines = [x for x in lines if x.startswith("savedcmd_") and "rustc" in x and ":=" in x]
    if len(lines) != 1:
        raise Failed(f"{path}: {len(lines)} lines with a command of rustc")
    return lines[0].split(":=", 1)[1].strip()


def command(line):
    """That command without its files and without what is only for the sample."""
    line = line.split("; ./tools")[0].replace("$(pound)", "#")
    line = re.sub(r"--extern \S+", "", line)
    line = re.sub(r"--out-dir \S+", "", line)
    line = re.sub(r"--emit=\S+", "", line)
    line = line.replace("--cfg MODULE", "").replace("-Zcrate-attr=no_std", "")
    line, files = re.subn(r"\S*rust_minimal\.rs\s*$", "", line.replace(" -Dwarnings", ""))
    editions = re.findall(r"--edition\S*", line)
    if files != 1 or editions != ["--edition=2021"]:
        raise Failed(f"the command of the sample is not as expected: {files} source files, {editions}")
    return line.strip()


def compile(tree, base, edition, out, name, rest):
    """Whether the compiler said yes and the object is there. The directory had none before."""
    line = f"{base.replace('--edition=2021', f'--edition={edition}')} --crate-name {name} --out-dir {quote(out)} {rest}"
    env = dict(os.environ, RUSTC_BOOTSTRAP="1")
    done = subprocess.run(line, shell=True, cwd=tree, env=env, capture_output=True, text=True)
    (out / f"{name}.log").write_text(done.stderr)
    errors = re.findall(r"^error.*", done.stderr, re.M)
    warnings = re.findall(r"^warning.*", done.stderr, re.M)
    print(f"edition {edition}: exit {done.returncode}, {len(errors)} lines with an error, {len(warnings)} with a warning")
    for found in (errors, warnings):
        for text, count in collections.Counter(found).most_common(12):
            print(f"{count:7} {text}")
    made = out / f"{name}.o"
    return line, done.returncode == 0 and made.is_file() and made.stat().st_size > 0


# What rustc and the kernel do not define here, and what never comes back from it.
NO_RETURN = re.compile(r"panic|unwrap_failed|expect_failed|_fail(E|$|[0-9])|mismatch_fail|__stack_chk_fail|RangeError.*report")
RETURN_THUNK = "__x86_return_thunk"
INDIRECT_THUNK = "__x86_indirect_thunk_"
NOTHING = re.compile(r"((cs|data16) )*(nop|int3|ud2|xchg +%ax,%ax|$)")
PREFIXES = {"cs", "ds", "es", "fs", "gs", "ss", "bnd", "notrack", "lock", "rep", "repz", "repnz", "data16", "addr32"}
WORD = 8


class Unsupported(Exception):
    """An object that this script cannot read. There is no result then."""


class Edge(typing.NamedTuple):
    kind: str  # "call": the frame of the caller stays. "tail": it is gone.
    live: int  # Bytes in use when control goes over, the return address of the caller included.
    target: tuple


class Function:
    """One function: the most that it has on the stack itself, its edges, and what is not known."""

    def __init__(self, name):
        self.name, self.depth, self.edges, self.problems, self.returns = name, WORD, [], [], False


class Sum(typing.NamedTuple):
    total: int
    chain: tuple  # Pairs of a function and how it was entered.
    problems: tuple  # Empty: every edge and frame below the function is known.


def tool(*command, **more):
    """What a tool printed, if it succeeded."""
    try:
        return subprocess.run(command, check=True, capture_output=True, text=True, **more).stdout
    except subprocess.CalledProcessError as e:
        raise Failed(f"{command[0]} ended with {e.returncode}: {e.stderr.strip()[:300]}") from e
    except OSError as e:
        raise Failed(f"cannot run {command[0]}: {e}") from e


class Object:
    """The code, symbols and relocations of one x86-64 object, by section and offset."""

    def __init__(self, path):
        self.path = str(path)
        header = tool("readelf", "-hW", path)
        if "X86-64" not in header or "REL (" not in header:
            raise Unsupported(f"{path}: not a relocatable x86-64 object")
        self.sections, self.symbols, self.names = {}, {}, {}
        self.exported = []  # Name and place of each global function.
        for line in tool("readelf", "-SW", path).splitlines():
            if m := re.match(r"\s*\[\s*(\d+)\] (\S+)\s+PROGBITS\s+\S+ \S+ (\S+) \S+\s+(\S+)", line):
                if "X" in m[4]:
                    if m[2] in self.sections.values():
                        raise Unsupported(f"{path}: two sections {m[2]}")
                    self.sections[int(m[1])] = m[2]
        for line in tool("readelf", "-sW", path).splitlines():
            part = line.split()
            if len(part) < 7 or not re.fullmatch(r"\d+:", part[0]):
                continue
            value, kind, bind, index = int(part[1], 16), part[3], part[4], part[6]
            if kind == "SECTION":
                if index.isdigit() and int(index) in self.sections:
                    name = self.sections[int(index)]
                    self.symbols.setdefault(name, set()).add((name, 0, "SECTION"))
            elif len(part) >= 8:
                name = part[7]
                inside = self.sections.get(int(index)) if index.isdigit() else None
                self.symbols.setdefault(name, set()).add((inside if index != "UND" else None, value, bind))
                if inside and kind == "FUNC" and bind == "GLOBAL":
                    self.exported.append((name, inside, value))
                if inside and kind in ("FUNC", "NOTYPE", "GNU_IFUNC") and not name.startswith(".L"):
                    old = self.names.get((inside, value))
                    # Of two names for one place the global one, or the first.
                    if old is None or old[1] == "LOCAL" != bind:
                        self.names[inside, value] = (name, bind)
        self.code = {name: [] for name in self.sections.values()}
        self.relocations = {name: {} for name in self.code}
        section = None
        for line in tool("objdump", "-drw", "--no-show-raw-insn", path).splitlines():
            if m := re.match(r"Disassembly of section (.*):$", line):
                section = m[1]
            elif m := re.match(r"\s+([0-9a-f]+): (R_X86_64_\w+)\s+(\S+)$", line):
                at = int(m[1], 16)
                self.relocations[section].setdefault(at, []).append((m[2], m[3]))
            elif m := re.match(r"\s*([0-9a-f]+):\t(.*?)(?:\s+([0-9a-f]+): (R_X86_64_\w+)\s+(\S+))?$", line):
                self.code[section].append((int(m[1], 16), m[2].split("#")[0].strip()))
                if m[3]:
                    self.relocations[section].setdefault(int(m[3], 16), []).append((m[4], m[5]))
        for section, code in self.code.items():
            # Code before the first symbol, but not the padding that the kernel asks for.
            first = min([v for s, v in self.names if s == section], default=math.inf)
            if any(at < first and not NOTHING.match(text) for at, text in code):
                self.names[section, code[0][0]] = (section, "LOCAL")


class Graph:
    """All functions of some objects. A function is (object, section, offset)."""

    def __init__(self, paths):
        self.objects = [Object(p) for p in paths]
        self.functions, self.globals, self.sums, self.part = {}, {}, {}, {}
        for o, obj in enumerate(self.objects):
            for (section, value), (name, bind) in obj.names.items():
                self.functions[o, section, value] = Function(name)
            for name, places in obj.symbols.items():
                for section, value, bind in places:
                    if section and bind in ("GLOBAL", "WEAK"):
                        self.globals.setdefault(name, []).append((o, section, value))
        count = collections.Counter(f.name for f in self.functions.values())
        for key, function in self.functions.items():
            if count[function.name] > 1:
                function.name = f"{Path(self.objects[key[0]].path).name}:{function.name}"
        # Whether a call comes back decides if the code after it is reached. Begin with nothing that
        # returns and read all functions with the answers of the round before. An answer only changes to
        # "returns", so this ends, and the order of functions and branches does not matter. What is left
        # has no path to a return, as a cycle without a base case.
        returns = dict.fromkeys(self.functions, False)
        while True:
            for key in self.functions:
                self.read(key, returns)
            found = {key: f.returns for key, f in self.functions.items()}
            if found == returns:
                break
            returns = found

    def key(self, name):
        found = [k for k, f in self.functions.items() if f.name == name]
        if len(found) != 1:
            raise KeyError(name)
        return found[0]

    def resolve(self, o, section, value, addend):
        """The place that a relocation means: a key, or the name of something undefined."""
        places = {p[:2] for p in self.objects[o].symbols.get(value, ())}
        if len(places) != 1:
            return None
        ((inside, base),) = places
        if inside:
            return (o, inside, base + addend)
        found = self.globals.get(value, [])
        if len(found) > 1:
            return None
        if found:
            other, inside, base = found[0]
            return (other, inside, base + addend)
        return value if addend == 0 else None

    def target(self, o, section, at, end, operand):
        """Where a branch goes: ("place", key), ("undefined", name), ("indirect", text) or ("unknown", text)."""
        inside = self.objects[o].relocations[section]
        found = [r for p in range(at, end) for r in inside.get(p, ())]
        if len(found) > 1:
            return "unknown", f"{len(found)} relocations"
        if operand.startswith("*"):
            # Through the table of addresses that the linker fills in, or not known.
            if not (found and "GOTPCREL" in found[0][0] and operand.endswith("(%rip)")):
                return "indirect", operand
        elif found and found[0][0] not in ("R_X86_64_PC32", "R_X86_64_PLT32"):
            return "unknown", found[0][0]
        if not found:
            m = re.match(r"([0-9a-f]+)\b", operand)
            return ("place", (o, section, int(m[1], 16))) if m else ("unknown", operand)
        name, addend = re.fullmatch(r"(.*?)([+-]0x[0-9a-f]+)?", found[0][1]).groups()
        # The field is relative to its own place, and the processor counts from its end.
        place = self.resolve(o, section, name, int(addend or "0", 16) + 4)
        if place is None:
            return "unknown", found[0][1]
        if isinstance(place, str):
            return ("indirect", place) if place.startswith(INDIRECT_THUNK) else ("undefined", place)
        return "place", place

    def read(self, key, returns):
        """Follow every path through one function with the depth of the stack.

        `returns` says which functions come back, and nothing here changes it. Where this has to give up
        on a path, the function may return, so that no caller loses the code after its call."""
        o, section, start = key
        function = self.functions[key]
        code = self.objects[o].code[section]
        places = [at for at, _ in code]
        first = bisect.bisect_left(places, start)
        after = [v for i, s, v in self.functions if (i, s) == (o, section) and v > start]
        last = bisect.bisect_left(places, min(after)) if after else len(code)
        function.depth, function.edges, function.problems, function.returns = WORD, [], [], False
        if first == last or places[first] != start:
            function.problems.append("no code at its symbol")
            function.returns = True
            return
        problems, edges = [], []
        seen, work = {}, [(first, WORD, None)]

        def go(where, depth, frame):
            work.append((where, depth, frame))

        while work:
            i, depth, frame = work.pop()
            if i >= last:
                problems.append("runs past its end")
                function.returns = True
                continue
            at, text = code[i]
            if i in seen:
                if seen[i] != (depth, frame):
                    problems.append(f"two depths of the stack at {at:#x}")
                continue
            seen[i] = (depth, frame)
            words = text.split(None, 1)
            while len(words) > 1 and words[0] in PREFIXES:
                words = words[1].split(None, 1)
            name, operand = words[0], words[1] if len(words) > 1 else ""
            end = places[i + 1] if i + 1 < len(code) else at + 16
            if name in ("ret", "retq"):
                function.returns = True
                if depth != WORD or operand:
                    problems.append(f"returns with {depth} bytes at {at:#x}")
                continue
            if name in ("ud2", "hlt", "int3"):
                continue
            if name in ("call", "callq"):
                kind, to = self.target(o, section, at, end, operand)
                back = True
                if kind == "place" and to in self.functions:
                    edges.append(Edge("call", depth, to))
                    back = returns[to]
                elif kind == "undefined":
                    problems.append(f"undefined {to}")
                    back = not NO_RETURN.search(to)
                elif kind == "indirect":
                    problems.append("indirect call")
                else:
                    problems.append(f"unknown call at {at:#x} to {to}")
                if back:
                    go(i + 1, depth, frame)
                continue
            if name.startswith("j") or name.startswith("loop"):
                kind, to = self.target(o, section, at, end, operand)
                if name not in ("jmp", "jmpq"):
                    go(i + 1, depth, frame)
                if kind == "undefined" and to == RETURN_THUNK:
                    function.returns = True
                    if depth != WORD:
                        problems.append(f"returns with {depth} bytes at {at:#x}")
                elif kind == "place" and to[:2] == (o, section) and start < to[2] and (not after or to[2] < min(after)):
                    j = bisect.bisect_left(places, to[2])
                    if j < len(places) and places[j] == to[2]:
                        go(j, depth, frame)
                    else:
                        problems.append(f"a jump into an instruction at {at:#x}")
                        function.returns = True
                elif kind == "place" and to == key and depth != WORD:
                    go(first, depth, frame)
                elif kind == "place" and to in self.functions:
                    function.returns |= returns[to]
                    edges.append(Edge("tail", depth, to))
                    if depth != WORD:
                        problems.append(f"a jump to another function with a frame at {at:#x}")
                elif kind == "undefined":
                    function.returns |= not NO_RETURN.search(to)
                    problems.append(f"undefined {to}")
                elif kind == "indirect":
                    function.returns = True
                    problems.append("indirect jump")
                else:
                    function.returns = True
                    problems.append(f"unknown jump at {at:#x} to {to}")
                continue
            if name in ("push", "pushq", "pushf", "pushfq"):
                depth += WORD
            elif name in ("pop", "popq", "popf", "popfq") and operand != "%rsp":
                depth -= WORD
                frame = None if operand == "%rbp" else frame
            elif name in ("leave", "leaveq") and frame is not None:
                depth, frame = frame - WORD, None
            elif m := re.fullmatch(r"\$(-?0x[0-9a-f]+),%rsp", operand) if name in ("sub", "subq", "add", "addq", "and", "andq") else None:
                value = int(m[1], 16)
                value -= (value >> 63) << 64
                if name.startswith("and"):
                    if value >= 0 or -value & (-value - 1):
                        problems.append(f"unknown change of %rsp at {at:#x}: {text}")
                    # At most so much more, if the stack was aligned to a word.
                    depth += max(0, -value - WORD)
                else:
                    depth += value if name.startswith("sub") else -value
            elif name in ("mov", "movq") and operand == "%rsp,%rbp":
                frame = depth
            elif name in ("mov", "movq") and operand == "%rbp,%rsp" and frame is not None:
                depth = frame
            elif (m := re.fullmatch(r"(-?0x[0-9a-f]+)?\((%rsp|%rbp)\),%rsp", operand)) and name in ("lea", "leaq") and (m[2] == "%rsp" or frame is not None):
                depth = (depth if m[2] == "%rsp" else frame) - int(m[1] or "0", 16)
            elif re.search(r"(^|,)%(rsp|esp|sp|spl)$", operand) and not name.startswith(("cmp", "test")) or name in ("enter", "leave", "leaveq", "pushw", "popw", "iretq", "sysret", "sysretq", "syscall", "pop", "popq"):
                problems.append(f"unknown change of %rsp at {at:#x}: {text}")
            elif re.search(r",%(rbp|ebp|bp|bpl)$", operand) and not name.startswith(("cmp", "test")):
                frame = None
            if depth < WORD:
                problems.append(f"less than nothing on the stack at {at:#x}")
                function.returns = True
                continue
            function.depth = max(function.depth, depth)
            go(i + 1, depth, frame)
        for i in range(first, last):
            text = code[i][1]
            if i not in seen and not NOTHING.match(text):
                problems.append(f"no path reaches {code[i][0]:#x}: {text}")
                break
        function.edges = sorted(set(edges))
        function.problems = sorted(set(problems))

    def cycles(self):
        """The functions that can reach themselves."""
        index, low, on, stack, found = {}, {}, set(), [], set()
        for root in self.functions:
            if root in index:
                continue
            work = [(root, iter(self.functions[root].edges))]
            index[root] = low[root] = len(index)
            stack.append(root)
            on.add(root)
            while work:
                key, edges = work[-1]
                for edge in edges:
                    to = edge.target
                    if to not in index:
                        index[to] = low[to] = len(index)
                        stack.append(to)
                        on.add(to)
                        work.append((to, iter(self.functions[to].edges)))
                        break
                    if to in on:
                        low[key] = min(low[key], index[to])
                    if to == key:
                        found.add(key)
                else:
                    work.pop()
                    if work:
                        low[work[-1][0]] = min(low[work[-1][0]], low[key])
                    if low[key] == index[key]:
                        part = []
                        while not part or part[-1] != key:
                            part.append(stack.pop())
                            on.discard(part[-1])
                        if len(part) > 1:
                            found |= set(part)
                        for member in part:
                            self.part[member] = key
        return found

    def walk(self, member, above, problems, rounds, sums):
        """The deepest path from `member` that enters no function of its cycle more than `rounds` times."""
        function = self.functions[member]
        best, chain = function.depth, ()
        for edge in function.edges:
            if self.part[edge.target] != self.part[member]:
                below = sums[edge.target]
                problems |= set(below.problems)
            elif above.count(edge.target) == rounds:
                continue
            else:
                below = self.walk(edge.target, (*above, edge.target), problems, rounds, sums)
            # Both count the word with the return address of a jump.
            total = edge.live + below.total - (WORD if edge.kind == "tail" else 0)
            if total > best:
                best, chain = total, ((edge.target, edge.kind, edge.live), *below.chain)
        problems |= {(function.name, p) for p in function.problems}
        return Sum(best, chain, ())

    def sum(self, key, rounds=1):
        """The largest sum along known edges from `key`, and all that is not known below it.

        `rounds` says how often a path may enter one function of a cycle."""
        if rounds not in self.sums:
            sums = self.sums[rounds] = {}
            self.part = {}
            cyclic = self.cycles()
            size = collections.Counter(self.part.values())
            # Callees first: parts of the graph are finished in that order.
            for member, part in self.part.items():
                if size[part] > 12:
                    raise Unsupported(f"a cycle of {size[part]} functions")
                problems = set()
                if member in cyclic:
                    names = sorted(self.functions[m].name for m, p in self.part.items() if p == part)
                    problems |= {(n, "recursion") for n in names}
                found = self.walk(member, (member,), problems, rounds, sums)
                sums[member] = found._replace(problems=tuple(sorted(problems)))
        return self.sums[rounds][key]


class Calls(dict):
    """The names of the callees of each function, and the graph that they are from."""

    graph = None


def functions(objects):
    """The bytes that each function has on the stack itself, and the functions that it calls or jumps to."""
    graph = Graph(objects)
    frame, calls = {}, Calls()
    calls.graph = graph
    for function in graph.functions.values():
        frame[function.name] = function.depth
        calls[function.name] = {graph.functions[e.target].name for e in function.edges}
    return frame, calls


def deepest(_frame, calls, name):
    """The largest sum from `name` and its chain, or an error if anything below it is not known."""
    graph = calls.graph
    result = graph.sum(graph.key(name))
    if result.problems:
        raise Unsupported(f"{name}: at least {result.total} bytes, and not known: {result.problems}")
    return result.total, (name, *(graph.functions[t].name for t, _, _ in result.chain))


def short(name):
    name = re.sub(r"\[[0-9a-f]+\]", "", name)
    name = re.sub(r"astrafs_core::|format2::|journal::|storage::|probe::Dev, |dyn Pages(, )?", "", name)
    return name[:90]


def entries(graph, o, wanted=ENTRIES):
    """The place of each entry in object `o`, which is the probe.

    Only a function `p_...` at the top of the crate `probe` is one, by its whole symbol in one of the
    two spellings of rustc. Not a longer name, a function in a module, a closure or a local symbol."""
    found = {}
    for entry in wanted:
        path = f"5probe{len(entry)}{entry}"
        symbol = re.compile(f"_RNvC(?:s[0-9A-Za-z]*_)?{path}|_ZN{path}17h[0-9a-f]{{16}}E")
        found[entry] = [(name, (o, *place)) for name, *place in graph.objects[o].exported if symbol.fullmatch(name)]
    wrong = [f"{entry} is missing" for entry, f in found.items() if not f]
    wrong += [f"{entry} is ambiguous: {', '.join(n for n, _ in f)}" for entry, f in found.items() if len(f) > 1]
    wrong += [f"{entry} has no code" for entry, f in found.items()
              if len(f) == 1 and "no code at its symbol" in graph.functions[f[0][1]].problems]
    if wrong:
        raise Failed("the probe is not complete: " + "; ".join(wrong))
    return {entry: f[0][1] for entry, f in found.items()}


def below(graph, key):
    """Every function that known edges reach from `key`, with itself."""
    found, work = {key}, [key]
    while work:
        for edge in graph.functions[work.pop()].edges:
            if edge.target not in found:
                found.add(edge.target)
                work.append(edge.target)
    return found


def report(graph, wanted):
    names = [f.name for f in graph.functions.values()]
    text = tool("c++filt", input="\n".join(names))
    shown = {n: short(s) for n, s in zip(names, text.splitlines(), strict=True)}
    print("Functions with more than 2,048 bytes of their own:")
    for function in sorted(graph.functions.values(), key=lambda f: -f.depth):
        if function.depth > 2048:
            print(f"{function.depth:7} {shown[function.name]}")
    cycles = collections.defaultdict(list)
    for key in graph.cycles():
        cycles[graph.part[key]].append(shown[graph.functions[key].name])
    print(f"Cycles in both objects: {len(cycles)}")
    for names in sorted(sorted(x) for x in cycles.values()):
        print("       ", "; ".join(names))
    for entry, key in wanted.items():
        function = graph.functions[key]
        result = graph.sum(key)
        kind = "PARTIAL, at least this on the known edges" if result.problems else "complete"
        print(f"{result.total:7} {entry}: {kind}")
        own = result.chain[0][2] if result.chain else function.depth
        print(f"        {own} in the frame of the entry, with what was inlined into it, and {result.total - own} below it")
        largest = max(graph.functions[k].depth for k in (key, *(t for t, _, _ in result.chain)))
        reached = sorted((graph.functions[k] for k in below(graph, key)), key=lambda f: (-f.depth, f.name))
        print(f"        largest frame on this path {largest}, on any path {reached[0].depth}")
        for f in reached:
            if f.depth > 2048:
                print(f"        over 2,048: {f.depth} {shown[f.name]}")
        print(f"        {function.depth:6} {shown[function.name]}")
        for target, how, live in result.chain:
            callee = graph.functions[target]
            print(f"        {callee.depth:6} {shown[callee.name]}, {how} with {live} above")
        if any(p == "recursion" for _, p in result.problems):
            print(f"        with each function of a cycle twice: {graph.sum(key, 2).total}")
        groups = collections.defaultdict(set)
        for name_of, problem in result.problems:
            if problem.startswith("undefined"):
                name = problem.split()[1]
                problem = "undefined, never returns" if NO_RETURN.search(name) else "undefined " + short(tool("c++filt", name).strip())
            groups[re.sub(r" at 0x.*", "", problem)].add(name_of)
        for problem, where in sorted(groups.items()):
            print(f"        not known: {problem}, in {len(where)} functions")
            if not problem.startswith("undefined"):
                for name in sorted(shown[n] for n in where):
                    print(f"            {name}")


def panics(paths):
    """The undefined symbols that look like a panic by their names."""
    found = set()
    for line in tool("nm", "-u", *paths).splitlines():
        if m := re.fullmatch(r"\s+[Uvw] (\S+)", line):
            if "panick" in m[1] or "_fail" in m[1]:
                found.add(m[1])
        elif line and not line.endswith(".o:"):
            raise Failed(f"nm printed something unknown: {line[:100]}")
    return sorted(found)


def run(tree, out, source="probe.rs", wanted=ENTRIES):
    if out.exists() and (not out.is_dir() or any(out.iterdir())):
        raise Failed(f"{out} is not an empty directory. Nothing in it was changed")
    line = sample(tree)
    base = command(line)
    other = out / "edition-2021"
    other.mkdir(parents=True)
    commands = [f"The sample:\n{line}\n"]

    def build(title, edition, where, name, rest):
        print(title)
        made, good = compile(tree, base, edition, where, name, rest)
        commands.append(f"{title}\n{made}\n")
        (out / "commands.txt").write_text("\n".join(commands))
        return good

    core = f"--emit=dep-info,metadata,obj,link {quote(CORE)}"
    build("The core as the kernel would build a module, only to compare:", 2021, other, "astrafs_core", core)
    if not build("The core with its own edition:", 2024, out, "astrafs_core", core):
        raise Failed("the core did not compile to an object")
    # By its path, so that it can be no other crate of this name.
    probe = f"--extern astrafs_core={quote(out / 'libastrafs_core.rlib')} --emit=dep-info,obj {quote(HERE / source)}"
    if not build("The probe:", 2024, out, "probe", probe):
        raise Failed("the probe did not compile to an object")
    paths = [out / "astrafs_core.o", out / "probe.o"]
    graph = Graph(paths)
    report(graph, entries(graph, 1, wanted))
    found = panics(paths)
    print(f"{len(found)} undefined symbols have `panick` or `_fail` in their names. That is a rule about names and no proof about panics")
    for name in found:
        print("   ", short(tool("c++filt", name).strip()))
    print(f"All {len(wanted)} entries have a report")


def main():
    args = sys.argv[1:]
    probe = PROBES.get(args[0]) if args else None
    args, probe = args[probe is not None:], probe or ("probe.rs", ENTRIES)
    if len(args) != 2 or args[0].startswith("--"):
        sys.exit("usage: run.py [--namespace | --supplied] LINUX_TREE OUT_DIR")
    try:
        run(Path(args[0]).resolve(), Path(args[1]).resolve(), *probe)
    except (Failed, Unsupported, OSError) as e:
        sys.stdout.flush()
        sys.exit(f"run.py: {e}")


if __name__ == "__main__":
    main()
