#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan
"""Tests of run.py: its stack analysis with small x86-64 objects from GNU as, and what a whole
run accepts as a result, with a stand-in for the compiler that gives it such objects.

usage: test_run.py [-v]

They need the tools of GNU binutils and no kernel tree and no Rust. Nothing is linked or loaded.
The stand-in shows how run.py reports, and says nothing about a real build.
Every number below includes the 8 bytes of a return address for each live function.
"""
import os
import re
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RUN = Path(__file__).resolve().parent / "run.py"
PROBE = runpy.run_path(str(RUN))
Graph, Unsupported = PROBE["Graph"], PROBE["Unsupported"]


def function(name, body, section=".text", bind=".globl"):
    lines = "\n".join(f"  {line.strip()}" for line in body.split(";"))
    return f'.section {section},"ax"\n{bind} {name}\n.type {name},@function\n{name}:\n{lines}\n.size {name}, .-{name}\n'


def frame(size, inner=""):
    return f"sub ${size},%rsp; {inner + ';' if inner else ''} add ${size},%rsp"


LEAF = function("localcallee", frame(1024) + "; ret", ".text.leaf", ".local")


class Stack(unittest.TestCase):
    def objects(self, *sources):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        paths = []
        for i, source in enumerate(sources):
            paths.append(Path(folder.name) / f"object{i}.o")
            subprocess.run(["as", "--64", "-o", paths[-1], "-"], input=source, text=True, check=True)
        return paths

    def total(self, name, *sources):
        frames, calls = PROBE["functions"](self.objects(*sources))
        return PROBE["deepest"](frames, calls, name)

    def complete(self, expected, name, *sources):
        total, chain = self.total(name, *sources)
        self.assertEqual(total, expected, chain)
        return chain

    def partial(self, least, name, problem, *sources):
        """At least `least` bytes, and the result says what it does not know. It gives no plain number."""
        paths = self.objects(*sources)
        graph = Graph(paths)
        result = graph.sum(graph.key(name))
        self.assertEqual(result.total, least)
        self.assertTrue(any(problem in p for _, p in result.problems), result.problems)
        frames, calls = PROBE["functions"](paths)
        with self.assertRaisesRegex(Unsupported, "at least"):
            PROBE["deepest"](frames, calls, name)

    # The two cases of the review of PR #61.
    def test_a_call_to_a_local_function_in_another_section(self):
        source = function("p_call", "call localcallee; ret") + LEAF
        text = subprocess.run(["objdump", "-r", *self.objects(source)], capture_output=True, text=True).stdout
        self.assertIn(".text.leaf-0x0000000000000004", text, "the relocation names the section")
        self.assertEqual(self.complete(1040, "p_call", source), ("p_call", "localcallee"))

    def test_an_address_is_no_call(self):
        first = function("p_reference", "lea external(%rip),%rax; ret")
        other = function("external", frame(3072) + "; ret")
        self.assertEqual(self.complete(8, "p_reference", first, other), ("p_reference",))

    def test_calls_within_a_section_and_to_another_object(self):
        near = function("near", frame(64) + "; ret", bind=".local")
        far = function("far", frame(512) + "; ret")
        for body, expected in [("call near; ret", 80), ("call far; ret", 528), ("call far@PLT; ret", 528),
                               ("call near; call far; call near; ret", 528),
                               (frame(100, "call near; call far") + "; ret", 628),
                               ("call *far@GOTPCREL(%rip); ret", 528)]:
            with self.subTest(body):
                self.complete(expected, "p", function("p", body) + near, far)

    def test_the_addend_selects_the_function(self):
        # Both callees are named by their section, with another addend.
        second = function("second", frame(2048) + "; ret", ".text.leaf", ".local")
        self.complete(1040, "p", function("p", "call localcallee; ret") + LEAF + second)
        self.complete(2064, "p", function("p", "call second; ret") + LEAF + second)
        self.partial(8, "p", "unknown call", function("p", "call localcallee+3; ret") + LEAF)

    def test_the_same_local_name_in_two_objects(self):
        def source(name, size):
            return function(name, "call helper; ret") + function("helper", frame(size) + "; ret", ".text.h", ".local")

        for order in [(("p_a", 256), ("p_b", 4000)), (("p_b", 4000), ("p_a", 256))]:
            sources = [source(*o) for o in order]
            self.assertEqual(self.complete(272, "p_a", *sources)[1][-7:], ":helper")
            self.complete(4016, "p_b", *sources)

    def test_a_tail_transfer_gives_its_frame_back(self):
        body = frame(512) + "; jmp localcallee"
        self.complete(1032, "p", function("p", body) + LEAF)
        self.complete(2056, "p", function("p", body.replace("512", "2048")) + LEAF)
        self.complete(1032, "p", function("p", "test %rdi,%rdi; je localcallee; ret") + LEAF)
        # The callee of the tail comes back to the caller of `p`, whose frame lives.
        self.complete(1032 + 108, "q", function("q", frame(100, "call p") + "; ret") + function("p", body) + LEAF)
        self.partial(1544, "p", "jump to another function with a frame",
                     function("p", "sub $512,%rsp; jmp localcallee") + LEAF)

    def test_only_what_is_live_at_the_call_counts(self):
        self.complete(1040, "p", function("p", "call localcallee; " + frame(900) + "; ret") + LEAF)
        body = "push %rbx; " + frame(100) + "; call localcallee; pop %rbx; ret"
        self.complete(1048, "p", function("p", body) + LEAF)

    def test_frames_by_the_frame_pointer(self):
        body = "push %rbp; mov %rsp,%rbp; push %rbx; sub $264,%rsp; call localcallee; lea -8(%rbp),%rsp; pop %rbx; pop %rbp; ret"
        self.complete(8 + 16 + 264 + 1032, "p", function("p", body) + LEAF)
        body = "push %rbp; mov %rsp,%rbp; and $-64,%rsp; sub $128,%rsp; call localcallee; leave; ret"
        self.complete(8 + 8 + 56 + 128 + 1032, "p", function("p", body) + LEAF)

    def test_what_never_comes_back_does_not_join_paths(self):
        # After the panic comes another block with another depth.
        body = "test %rdi,%rdi; je 1f; sub $64,%rsp; call my_panic; 1: ret"
        self.partial(72, "p", "undefined my_panic", function("p", body))
        end = function("stop", "ud2", bind=".local")
        self.complete(80, "p", function("p", body.replace("my_panic", "stop")) + end)

    def test_the_kernel_returns_through_a_thunk(self):
        leaf = LEAF.replace("  ret", "  jmp __x86_return_thunk")
        self.complete(1040, "p", function("p", "call localcallee; jmp __x86_return_thunk") + leaf)

    def test_calls_that_nobody_can_follow(self):
        for body in ["call *%rax; ret", "call *16(%rax); ret", "call __x86_indirect_thunk_r11; ret"]:
            with self.subTest(body):
                self.partial(1040, "p", "indirect call", function("p", "call localcallee; " + body) + LEAF)
        for body in ["jmp *%rax", "cs jmp __x86_indirect_thunk_r11"]:
            with self.subTest(body):
                self.partial(8, "p", "indirect jump", function("p", body))
        # A pointer to a known function does not make the call known.
        self.partial(8, "p", "indirect call", function("p", "lea localcallee(%rip),%rax; call *%rax; ret") + LEAF)
        self.partial(8, "p", "undefined memcpy", function("p", "call memcpy; ret"))
        # It is seen from every caller.
        self.partial(16, "q", "indirect call", function("q", "call p; ret") + function("p", "call *%rax; ret"))

    def test_recursion(self):
        self.partial(24, "p", "recursion", function("p", frame(16, "call p") + "; ret"))
        # Without a base case `q` would never get to its second call.
        both = function("p", "test %edi,%edi; je 1f; " + frame(100, "call q") + "; 1: ret") + function("q", frame(200, "call p; call localcallee") + "; ret")
        self.partial(108 + 208 + 1032, "p", "recursion", both + LEAF)
        graph = Graph(self.objects(both + LEAF))
        self.assertEqual(graph.sum(graph.key("p"), 2).total, 2 * (108 + 208) + 1032)
        self.partial(8 + 108 + 208 + 1032, "r", "recursion", function("r", "call p; ret") + both + LEAF)

    def recursive(self, name, returns, targets, sums, *sources):
        """What `name` calls, and its sum and chain for each number of rounds. Recursion is all that is not known."""
        graph = Graph(self.objects(*sources))
        key = graph.key(name)
        function = graph.functions[key]
        self.assertEqual(function.returns, returns)
        self.assertEqual({(e.kind, graph.functions[e.target].name) for e in function.edges}, targets)
        for rounds, (total, chain) in enumerate(sums, 1):
            result = graph.sum(key, rounds)
            self.assertEqual((result.total, [name, *(graph.functions[t].name for t, _, _ in result.chain)]), (total, chain))
            self.assertEqual({p for _, p in result.problems}, {"recursion"})
        return graph

    # The case of the second review of PR #61: one function, two orders of its blocks.
    def test_a_call_after_a_recursive_call(self):
        recurse = "push %rbx; dec %edi; call p; call localcallee; pop %rbx; ret"
        for body in [f"jne 1f; ret; 1: {recurse}", f"je 1f; {recurse}; 1: ret"]:
            with self.subTest(body):
                source = function("p", "test %edi,%edi; " + body) + LEAF
                sums = [(1048, ["p", "localcallee"]), (1064, ["p", "p", "localcallee"])]
                self.recursive("p", True, {("call", "p"), ("call", "localcallee")}, sums, source)

    def test_a_call_after_a_mutually_recursive_call(self):
        for base in ["jne 1f; ret; 1: {}", "je 1f; {}; 1: ret"]:
            p = function("p", "test %edi,%edi; " + base.format("push %rbx; call q; call localcallee; pop %rbx; ret"))
            # `q` has no base case of its own. It returns because `p` does.
            q = function("q", frame(100, "call p; call localcallee") + "; ret")
            for source in [p + q + LEAF, q + p + LEAF]:
                with self.subTest(source):
                    sums = [(16 + 108 + 1032, ["p", "q", "localcallee"]),
                            (2 * (16 + 108) + 1032, ["p", "q", "p", "q", "localcallee"])]
                    self.recursive("p", True, {("call", "q"), ("call", "localcallee")}, sums, source)
                    sums = [(108 + 16 + 1032, ["q", "p", "localcallee"])]
                    self.recursive("q", True, {("call", "p"), ("call", "localcallee")}, sums, source)

    def test_a_recursive_tail_transfer_returns_with_its_target(self):
        p = function("p", "test %edi,%edi; jne 1f; ret; 1: jmp q")
        q = function("q", "dec %edi; jmp p")
        caller = function("r", "call q; call localcallee; ret")
        for source in [p + q, q + p]:
            graph = self.recursive("q", True, {("tail", "p")}, [(8, ["q"])], caller + source + LEAF)
            self.assertEqual(graph.sum(graph.key("r")).total, 1040)

    def test_recursion_without_a_base_case_never_returns(self):
        # The leaf cannot run: every path to it is behind a call that does not come back.
        alone = function("p", "call p; call localcallee; ret")
        p, q = function("p", "call q; call localcallee; ret"), function("q", "call p; call localcallee; ret")
        tails = function("p", "jmp q") + function("q", "jmp p")
        for source, target in [(alone, "p"), (p + q, "q"), (q + p, "q"), (tails, None)]:
            with self.subTest(source):
                graph = Graph(self.objects(function("r", "call p; call localcallee; ret") + source + LEAF))
                key = graph.key("p")
                self.assertFalse(graph.functions[key].returns)
                self.assertFalse(graph.functions[graph.key("r")].returns)
                self.assertNotIn("localcallee", [graph.functions[e.target].name for e in graph.functions[key].edges])
                problems = {p.split(" 0x")[0] for _, p in graph.sum(graph.key("r")).problems}
                self.assertEqual(problems, {"recursion", "no path reaches"})

    def test_an_unknown_end_may_return(self):
        for body in ["jmp localcallee+3", "nop", "pop %rax; pop %rax; ret"]:
            with self.subTest(body):
                graph = Graph(self.objects(function("p", "call q; call localcallee; ret") + LEAF, function("q", body) + LEAF))
                names = {graph.functions[e.target].name for e in graph.functions[graph.key("p")].edges}
                self.assertEqual(names, {"q", "object0.o:localcallee"})
                self.assertTrue(graph.sum(graph.key("p")).problems)

    def test_frames_that_are_not_understood(self):
        for body, problem in [("sub %rax,%rsp; add %rax,%rsp; ret", "unknown change of %rsp"),
                              ("mov %rdi,%rsp; ret", "unknown change of %rsp"),
                              ("pop %rsp; ret", "unknown change of %rsp"),
                              ("leave; ret", "unknown change of %rsp"),
                              ("add $64,%rsp; ret", "less than nothing"),
                              ("sub $64,%rsp; ret", "returns with 72 bytes"),
                              ("test %rdi,%rdi; je 1f; sub $64,%rsp; 1: ret", "two depths"),
                              ("1: push %rax; jmp 1b", "two depths"),
                              ("nop", "runs past its end"),
                              ("ret; call localcallee; ret", "no path reaches")]:
            with self.subTest(body):
                graph = Graph(self.objects(function("p", body) + LEAF))
                result = graph.sum(graph.key("p"))
                self.assertTrue(any(problem in p for _, p in result.problems), result.problems)

    def test_objects_that_are_not_understood(self):
        path = self.objects(function("p", "ret"))[0]
        path.write_bytes(path.read_bytes()[:18] + b"\xf3\x00" + path.read_bytes()[20:])
        with self.assertRaises(Unsupported):
            Graph([path])
        same = '.section .text.a,"ax",@progbits,unique,1\nret\n.section .text.a,"ax",@progbits,unique,2\nret\n'
        with self.assertRaisesRegex(Unsupported, "two sections"):
            Graph(self.objects(same))


ENTRIES = ("p_lookup", "p_start", "p_resume", "p_commit", "p_checkpoint", "p_recover", "p_create")
NAMESPACE = ("p_inode", "p_claims", "p_floor", "p_name", "p_list", "p_file", "p_mkdir", "p_link", "p_unlink", "p_rmdir",
             "p_rename", "p_unnamed", "p_attributes", "p_symlink", "p_plan", "p_memory")
SUPPLIED = ("p_notes", "p_work", "p_space", "p_name", "p_create", "p_link", "p_unlink", "p_rmdir", "p_rename", "p_unnamed",
            "p_attributes", "p_symlink")
COMMAND = "savedcmd_samples/rust/rust_minimal.o := RUST_MODFILE=x ./rustc --edition=2021 -Dwarnings --cfg MODULE --out-dir samples/rust --emit=obj=x --extern kernel samples/rust/rust_minimal.rs; ./tools/objtool/objtool x\n"
# Assembles $FAKE/CRATE.s, or CRATE.2021.s for the comparison. Without that file it fails.
COMPILER = """#!/bin/sh
set -eu
echo "$*" >> "$FAKE/calls"
end=
for word; do
    case "$word" in --edition=2021) end=.2021 ;; esac
done
while [ $# -gt 0 ]; do
    case "$1" in
        --out-dir) out=$2 ;;
        --crate-name) crate=$2 ;;
    esac
    shift
done
[ ! -e "$FAKE/$crate$end.none" ] || exit 0
[ -e "$FAKE/$crate$end.s" ] || { echo "error: no $crate" >&2; exit 1; }
as --64 -o "$out/$crate.o" "$FAKE/$crate$end.s"
[ ! -e "$FAKE/$crate$end.bad" ] || exit 1
"""


def old(name, crate="probe", tail="17h0123456789abcdefE"):
    """A symbol of rustc in its older spelling, and below in the one that the kernel asks for."""
    return f"_ZN{len(crate)}{crate}{len(name)}{name}{tail}"


def new(name, crate="probe", mark="s1a2B_"):
    return f"_RNvC{mark}{len(crate)}{crate}{len(name)}{name}"


class Run(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.top = Path(folder.name)
        self.tree, self.out, self.fake, self.bin = (self.top / n for n in ("tree", "out", "fake", "bin"))
        for path in (self.tree / "samples/rust", self.fake, self.bin):
            path.mkdir(parents=True)
        self.sample = self.tree / "samples/rust/.rust_minimal.o.cmd"
        self.sample.write_text(COMMAND)
        self.program(self.tree / "rustc", COMPILER)
        self.source("astrafs_core", function("core_function", "ret"))
        self.count = 0

    def program(self, path, text):
        path.write_text(text)
        path.chmod(0o755)

    def source(self, crate, text):
        (self.fake / f"{crate}.s").write_text(text)

    def probe(self, names, more=""):
        self.source("probe", "".join(function(n, frame(64) + "; ret") for n in names) + more)

    def run_it(self):
        env = dict(os.environ, FAKE=str(self.fake), PATH=f"{self.bin}:{os.environ['PATH']}")
        return subprocess.run([sys.executable, "-I", RUN, self.tree, self.out], env=env, capture_output=True, text=True)

    def fresh(self):
        self.count += 1
        self.out = self.top / f"out{self.count}"

    def good(self):
        self.fresh()
        done = self.run_it()
        self.assertEqual((done.returncode, done.stderr), (0, ""), done.stdout)
        self.assertTrue(done.stdout.endswith("All 7 entries have a report\n"), done.stdout)
        found = [m[1] for m in re.finditer(r"^ +\d+ (p_\w+): (?:complete|PARTIAL)", done.stdout, re.M)]
        self.assertEqual(found, list(ENTRIES))
        return done.stdout

    def bad(self, *reasons):
        self.fresh()
        self.refused(*reasons)

    def refused(self, *reasons):
        done = self.run_it()
        self.assertNotEqual(done.returncode, 0, done.stdout)
        self.assertTrue(done.stderr.startswith("run.py: "), done.stderr)
        self.assertNotIn("Traceback", done.stderr)
        self.assertNotIn("have a report", done.stdout)
        for reason in reasons:
            self.assertIn(reason, done.stderr)

    def test_all_entries_in_both_spellings(self):
        for spelling in (old, new, lambda n: new(n, mark="")):
            self.probe([spelling(n) for n in reversed(ENTRIES)])
            self.assertEqual(self.good().count(": complete\n        72 in the frame of the entry"), 7)

    def test_a_missing_entry_is_no_result(self):
        for some in [(), ("p_lookup",), *(tuple(x for x in ENTRIES if x != e) for e in ENTRIES)]:
            for spelling in (old, new):
                with self.subTest(some):
                    self.probe([spelling(n) for n in some], function("other", "ret"))
                    self.bad(*(f"{e} is missing" for e in ENTRIES if e not in some))

    def test_nothing_stands_for_an_entry(self):
        rest = [new(n) for n in ENTRIES if n != "p_start"]
        others = {
            "a longer name": function(new("p_start_again"), "ret"),
            "the end of a longer name": function(new("up_start"), "ret"),
            "a function in a module": function("_RNvNtCs1a2B_5probe5inner7p_start", "ret"),
            "a closure in it": function("_RNCNvCs1a2B_5probe7p_start0B3_", "ret"),
            "another crate": function(new("p_start", "probe2"), "ret"),
            "a part of the name": function("x" + new("p_start"), "ret") + function(new("p_start") + ".cold", "ret"),
            "an older name without its hash": function(old("p_start", tail="E"), "ret"),
            "a local symbol": function(new("p_start"), "ret", bind=".local"),
            "data": f'.data\n.globl {new("p_start")}\n.type {new("p_start")},@object\n{new("p_start")}: .quad 0\n',
            "data among the code": f'.text\n.globl {new("p_start")}\n.type {new("p_start")},@object\n{new("p_start")}: ret\n',
            "a use of it": function("user", f"call {new('p_start')}; ret"),
        }
        for name, more in others.items():
            with self.subTest(name):
                self.probe(rest, more)
                self.bad("p_start is missing")
        self.source("astrafs_core", function(new("p_start"), "ret"))
        self.probe(rest)
        self.bad("p_start is missing")

    def test_two_functions_for_an_entry(self):
        for second in (old("p_start"), new("p_start", mark="s9_")):
            self.probe([new(n) for n in ENTRIES] + [second])
            self.bad("p_start is ambiguous", second)
        self.probe([new(n) for n in ENTRIES if n != "p_start"], f'.text\n.globl {new("p_start")}\n.type {new("p_start")},@function\n{new("p_start")}:\n')
        self.bad("p_start has no code")

    def test_two_entries_with_the_same_code(self):
        # The compiler may merge equal functions. Each name still has its report.
        alias = f".globl {new('p_resume')}\n.type {new('p_resume')},@function\n.set {new('p_resume')},{new('p_start')}\n"
        self.probe([new(n) for n in ENTRIES if n != "p_resume"], alias)
        self.good()

    def test_a_partial_entry_is_a_result(self):
        self.probe([new(n) for n in ENTRIES if n != "p_commit"], function(new("p_commit"), frame(256, "call *%rax") + "; ret"))
        text = self.good()
        self.assertEqual(text.count(": complete"), 6)
        self.assertIn("264 p_commit: PARTIAL, at least this on the known edges\n", text)
        self.assertIn("not known: indirect call, in 1 functions\n            probe::p_commit\n", text)

    def test_what_a_report_says(self):
        self.source("astrafs_core", function("big", frame(3000) + "; ret") + function("deep", frame(2600, "call around") + "; ret")
                    + function("around", "test %edi,%edi; je 1f; call around; 1: ret"))
        self.probe([new(n) for n in ENTRIES if n != "p_create"],
                   function(new("p_create"), "sub $100,%rsp; call deep; sub $20,%rsp; call big; add $120,%rsp; ret"))
        text = self.good()
        # The deepest path goes through the larger frame here, and 128 bytes are in use at that call.
        self.assertIn("""   3136 p_create: PARTIAL, at least this on the known edges
        128 in the frame of the entry, with what was inlined into it, and 3008 below it
        largest frame on this path 3008, on any path 3008
        over 2,048: 3008 big
        over 2,048: 2608 deep
           128 probe::p_create
          3008 big, call with 128 above
        with each function of a cycle twice: 3136
        not known: recursion, in 1 functions
            around
""", text)
        self.assertIn("Cycles in both objects: 1\n        around\n", text)
        self.assertEqual(text.count("over 2,048"), 2)

    def test_undefined_symbols(self):
        names = [new(n) for n in ENTRIES]
        self.probe(names)
        self.assertIn("\n0 undefined symbols have `panick` or `_fail` in their names", self.good())
        self.probe(names, function("user", "call memcpy; call my_panicking; call unwrap_failed; call panic_is_no_match; ret"))
        self.source("astrafs_core", function("core_function", "call my_panicking; ret"))
        self.assertIn("\n2 undefined symbols have `panick` or `_fail` in their names", self.good())

    def test_a_failed_nm_counts_nothing(self):
        self.probe([new(n) for n in ENTRIES])
        for body in ["exit 2", "echo; echo x.o:; echo '                 U memcpy'; echo broken >&2; exit 2", "kill -9 $$"]:
            with self.subTest(body):
                self.program(self.bin / "nm", f"#!/bin/sh\n{body}\n")
                self.bad("nm ended with")
        self.program(self.bin / "nm", "#!/bin/sh\necho something else\n")
        self.bad("nm printed something unknown")
        with self.assertRaisesRegex(PROBE["Failed"], "cannot run no-such-tool"):
            PROBE["tool"]("no-such-tool")
        self.program(self.bin / "nm", "#!/bin/sh\nexit 0\n")
        self.assertIn("\n0 undefined symbols", self.good())

    def test_another_failed_tool(self):
        self.probe([new(n) for n in ENTRIES])
        for name in ("readelf", "objdump", "c++filt"):
            with self.subTest(name):
                self.program(self.bin / name, "#!/bin/sh\ncat > /dev/null < /dev/null\nexit 3\n")
                self.bad(f"{name} ended with 3")
                (self.bin / name).unlink()

    def test_a_failed_compiler(self):
        self.probe([new(n) for n in ENTRIES])
        for crate, says in [("astrafs_core", "the core did not compile"), ("probe", "the probe did not compile")]:
            for mark in ("none", "bad"):  # Success without an object, and an object without success.
                with self.subTest((crate, mark)):
                    (self.fake / f"{crate}.{mark}").touch()
                    self.bad(says)
                    (self.fake / f"{crate}.{mark}").unlink()
        # The other edition has its own directory and helps nobody.
        (self.fake / "astrafs_core.2021.s").write_text(function("core_function", "ret"))
        self.good()
        (self.fake / "astrafs_core.none").touch()
        self.bad("the core did not compile")
        (self.fake / "astrafs_core.none").unlink()
        (self.fake / "astrafs_core.s").unlink()
        self.bad("the core did not compile")

    def test_only_an_empty_directory(self):
        self.probe([new(n) for n in ENTRIES])
        self.good()
        before = {p: p.read_bytes() for p in self.out.rglob("*") if p.is_file()}
        self.assertGreaterEqual(len(before), 5)
        (self.fake / "probe.s").unlink()
        self.refused("is not an empty directory")
        self.assertEqual(before, {p: p.read_bytes() for p in self.out.rglob("*") if p.is_file()})
        self.fresh()
        self.out.write_text("a file")
        self.refused("is not an empty directory")
        self.assertEqual(self.out.read_text(), "a file")
        self.fresh()
        self.out.mkdir()
        self.refused("the probe did not compile")

    def test_a_space_in_the_paths(self):
        self.probe([new(n) for n in ENTRIES])
        self.tree = self.tree.rename(self.top / "a tree")
        self.sample = self.tree / "samples/rust/.rust_minimal.o.cmd"
        self.top = self.top / "an output"
        self.good()

    def test_the_command_of_the_sample(self):
        self.probe([new(n) for n in ENTRIES])
        self.good()
        calls = (self.fake / "calls").read_text().splitlines()
        self.assertEqual([c.split()[0] for c in calls], ["--edition=2021", "--edition=2024", "--edition=2024"])
        for call in calls:
            for word in ("-Dwarnings", "MODULE", "kernel", "objtool", "rust_minimal"):
                self.assertNotIn(word, call)
        self.assertIn(f"--extern astrafs_core={self.out.resolve()}/libastrafs_core.rlib", calls[2])
        text = (self.out / "commands.txt").read_text()
        self.assertIn(COMMAND.split(":= ")[1].strip(), text)
        self.assertEqual(text.count("RUST_MODFILE=x ./rustc"), 4)
        for change, says in [(("--edition=2021 ", ""), "not as expected"), (("2021", "2024"), "not as expected"),
                             (("--edition=2021", "--edition=2021 --edition=2024"), "not as expected"),
                             (("rust_minimal.rs", "other.rs"), "not as expected"),
                             (("./rustc", "./cc"), "0 lines"), ((COMMAND, ""), "0 lines"), ((COMMAND, COMMAND * 2), "2 lines")]:
            with self.subTest(change):
                self.sample.write_text(COMMAND.replace(*change))
                self.bad(says)
                self.assertFalse(self.out.exists())
        self.sample.unlink()
        self.bad("no command of the sample")


class Namespace(unittest.TestCase):
    """The second probe, with the same rules as the first."""
    setUp, program, source, probe, fresh = Run.setUp, Run.program, Run.source, Run.probe, Run.fresh

    def run_it(self, *flags):
        self.fresh()
        env = dict(os.environ, FAKE=str(self.fake), PATH=f"{self.bin}:{os.environ['PATH']}")
        return subprocess.run([sys.executable, "-I", RUN, *flags, self.tree, self.out], env=env, capture_output=True, text=True)

    def test_its_entries_are_the_functions_of_its_source(self):
        text = (RUN.parent / "namespace.rs").read_text()
        self.assertEqual(tuple(re.findall(r"^pub fn (p_\w+)", text, re.M)), NAMESPACE)
        self.assertEqual(len(NAMESPACE), 16)
        self.assertFalse(set(NAMESPACE) & set(ENTRIES))

    def test_all_entries_in_both_spellings(self):
        for spelling in (old, new):
            self.probe([spelling(n) for n in reversed(NAMESPACE)])
            done = self.run_it("--namespace")
            self.assertEqual((done.returncode, done.stderr), (0, ""), done.stdout)
            self.assertTrue(done.stdout.endswith("All 16 entries have a report\n"), done.stdout)
            found = [m[1] for m in re.finditer(r"^ +\d+ (p_\w+): complete", done.stdout, re.M)]
            self.assertEqual(found, list(NAMESPACE))
        probes = [c for c in (self.fake / "calls").read_text().splitlines() if " probe " in c]
        self.assertTrue(probes and all(c.endswith("/namespace.rs") for c in probes), probes)

    def test_each_missing_entry_is_detected(self):
        for some in [(), NAMESPACE[:1], ENTRIES, *(tuple(x for x in NAMESPACE if x != e) for e in NAMESPACE)]:
            with self.subTest(some):
                self.probe([new(n) for n in some])
                done = self.run_it("--namespace")
                self.assertNotEqual(done.returncode, 0, done.stdout)
                self.assertNotIn("have a report", done.stdout)
                for entry in NAMESPACE:
                    self.assertEqual(f"{entry} is missing" in done.stderr, entry not in some, done.stderr)

    def test_one_probe_is_not_the_other(self):
        self.probe([new(n) for n in NAMESPACE])
        self.assertIn("p_lookup is missing", self.run_it().stderr)
        for flags in (["--names"], ["--namespace", "--namespace"], ["more"]):
            done = self.run_it(*flags)
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("usage: run.py", done.stderr)



class Supplied(unittest.TestCase):
    """The third probe: working memory in pages of the host, with the same rules."""
    setUp, program, source, probe, fresh = Run.setUp, Run.program, Run.source, Run.probe, Run.fresh
    run_it = Namespace.run_it

    def test_its_entries_are_the_functions_of_its_source(self):
        text = (RUN.parent / "supplied.rs").read_text()
        self.assertEqual(tuple(re.findall(r"^pub fn (p_\w+)", text, re.M)), SUPPLIED)
        self.assertEqual(len(SUPPLIED), 12)

    def test_each_operation_makes_its_working_memory(self):
        text = (RUN.parent / "supplied.rs").read_text()
        code = "\n".join(line for line in text.splitlines() if not line.strip().startswith("//"))
        bodies = dict(re.findall(r"^pub fn (p_\w+)(.*?)^}", code, re.M | re.S))
        self.assertEqual(tuple(bodies), SUPPLIED)
        for entry, body in bodies.items():
            with self.subTest(entry):
                makes = {"p_notes": "Notes::new()", "p_work": "Work::new(", "p_name": "Work::new(",
                         "p_space": "FileSpace::new(", "p_symlink": "FileSpace::new("}.get(entry, "names!(")
                self.assertIn(makes, body)
        self.assertIn("Work::new(", re.search(r"^macro_rules! names .*?^}", code, re.M | re.S)[0])
        self.assertNotRegex(code, r"\b(Workspace|FileWork)\b")

    def test_all_entries_in_both_spellings(self):
        for spelling in (old, new):
            self.probe([spelling(n) for n in reversed(SUPPLIED)])
            done = self.run_it("--supplied")
            self.assertEqual((done.returncode, done.stderr), (0, ""), done.stdout)
            self.assertTrue(done.stdout.endswith("All 12 entries have a report\n"), done.stdout)
            found = [m[1] for m in re.finditer(r"^ +\d+ (p_\w+): complete", done.stdout, re.M)]
            self.assertEqual(found, list(SUPPLIED))
        probes = [c for c in (self.fake / "calls").read_text().splitlines() if " probe " in c]
        self.assertTrue(probes and all(c.endswith("/supplied.rs") for c in probes), probes)

    def test_each_missing_entry_is_detected(self):
        for some in [(), SUPPLIED[:1], ENTRIES, NAMESPACE, *(tuple(x for x in SUPPLIED if x != e) for e in SUPPLIED)]:
            with self.subTest(some):
                self.probe([new(n) for n in some])
                done = self.run_it("--supplied")
                self.assertNotEqual(done.returncode, 0, done.stdout)
                self.assertNotIn("have a report", done.stdout)
                for entry in SUPPLIED:
                    self.assertEqual(f"{entry} is missing" in done.stderr, entry not in some, done.stderr)

    def test_one_probe_at_a_time(self):
        self.probe([new(n) for n in SUPPLIED])
        self.assertIn("p_lookup is missing", self.run_it().stderr)
        self.assertIn("p_inode is missing", self.run_it("--namespace").stderr)
        for flags in (["--supplied", "--namespace"], ["--namespace", "--supplied"], ["--supplied", "--supplied"]):
            done = self.run_it(*flags)
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("usage: run.py", done.stderr)


if __name__ == "__main__":
    unittest.main()
