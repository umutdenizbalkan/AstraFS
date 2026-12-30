#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan
"""Tests of the stack analysis in run.py with small x86-64 objects from GNU as.

usage: test_run.py [-v]

They need `as`, `objdump` and `readelf`, and no kernel tree. Nothing is linked or run.
Every number below includes the 8 bytes of a return address for each live function.
"""
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path

PROBE = runpy.run_path(str(Path(__file__).resolve().parent / "run.py"))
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


if __name__ == "__main__":
    unittest.main()
