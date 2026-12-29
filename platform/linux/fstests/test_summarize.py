# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan

"""What the summarizer may conclude from an output, and what not.

    python3 -B platform/linux/fstests/test_summarize.py
"""

import tempfile
import unittest
from pathlib import Path

import summarize


def classify(test, output, mode="format2", outcome="fail"):
    """The class, milestone and evidence of one result with this output."""
    with tempfile.TemporaryDirectory() as work:
        saved = Path(work, "s0", "tests", test.replace("/", "-"))
        saved.mkdir(parents=True)
        saved.joinpath("x.out.bad").write_text(output)
        row = {"test": test, "outcome": outcome, "mode": mode, "reason": "output mismatch"}
        return summarize.classify(row, {"outcome": "pass"}, work)


class Classes(unittest.TestCase):
    AMBIGUOUS = [
        "cat: test/a: Permission denied",
        "mmap: Operation not permitted",
        "access(TEST_DIR/a, 0) returns -1",
        "delta1 has value of 0",
        "delta1 has value of 900",
        "r a 644 file owned by (0/0) as user/group(0/0)  FAIL",
        "open_by_handle(test/a) returned 116 incorrectly on a linked file!",
    ]

    def test_an_ambiguous_output_is_provisional(self):
        for output in self.AMBIGUOUS:
            # No fstests case has this number, so nobody has reviewed it.
            cls, milestone, evidence = classify("generic/000", output)
            self.assertEqual((cls, milestone), summarize.PROVISIONAL, output)
            self.assertNotEqual(evidence, "")

    def test_a_review_counts_for_its_output_only(self):
        for test, (cls, _, reason) in summarize.REVIEWED_FORMAT2.items():
            found = classify(test, "delta1 has value of 900\nsomething else")
            self.assertEqual(found[:2], summarize.PROVISIONAL, test)
            self.assertNotIn(reason, found[2])
        found = classify("generic/192", "delta1 has value of 0")
        self.assertEqual(found[:2], summarize.RESTRICTED)
        self.assertIn("noatime", found[2])

    def test_a_stale_handle_says_which_way(self):
        output = "open_by_handle(test/a) returned 116 incorrectly on a linked file!"
        for test in ("generic/426", "generic/467", "generic/756"):
            self.assertIn("within one mount", classify(test, output)[2])
        for test in ("generic/477", "generic/777"):
            self.assertIn("the test remounts", classify(test, output)[2])

    def test_a_clear_output_keeps_its_class(self):
        found = classify("generic/294", "mount: unsupported option ro")
        self.assertEqual(found[:2], summarize.unsupported("untracked"))

    def test_other_modes_are_as_before(self):
        # Version 3 stores no modes and times. Its published table has these classes.
        for output in ("cat: test/a: Permission denied", "delta1 has value of 0"):
            self.assertEqual(classify("generic/192", output, "astrafs")[:2], summarize.POSIX1)


if __name__ == "__main__":
    unittest.main()
