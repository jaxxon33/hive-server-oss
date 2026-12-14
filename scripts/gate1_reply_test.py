#!/usr/bin/env python3
"""Tests for scripts/gate1_reply.py: python3 scripts/gate1_reply_test.py"""
import json
import os
import subprocess
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "gate1_reply.py")
MOCK = os.path.join(HERE, "..", "tools", "mock-provider.py")
AGENT, OTHER = "a" * 64, "b" * 64


def msg(i, content, pubkey=AGENT, kind=9):
    return {"id": f"e{i}", "pubkey": pubkey, "kind": kind, "content": content}


def run(messages, expect=None):
    env = {k: v for k, v in os.environ.items() if k != "E2E_EXPECT_REPLY"}
    if expect is not None:
        env["E2E_EXPECT_REPLY"] = expect
    return subprocess.run([sys.executable, SCRIPT, AGENT], input=json.dumps(messages),
                          capture_output=True, text=True, env=env)


class Gate1Reply(unittest.TestCase):
    answer = subprocess.run([sys.executable, MOCK, "--answer"], capture_output=True,
                            text=True, check=True).stdout.rstrip("\n")

    def test_no_reply_yet_prints_nothing(self):
        r = run([msg(0, "What is 2 plus 3?", OTHER)], self.answer)
        self.assertEqual((r.returncode, r.stdout), (0, ""))

    def test_exact_mock_answer_passes(self):
        r = run([msg(0, "What is 2 plus 3?", OTHER), msg(1, self.answer)], self.answer)
        self.assertEqual((r.returncode, r.stdout), (0, f"e1 {self.answer}\n"))

    def test_wrong_text_fails(self):
        r = run([msg(1, "2 plus 3 is 5.")], self.answer)
        self.assertEqual(r.returncode, 1)
        self.assertIn("2 plus 3 is 5.", r.stderr)

    def test_trailing_newline_fails(self):
        self.assertEqual(run([msg(1, self.answer + "\n")], self.answer).returncode, 1)

    def test_first_reply_is_checked_in_the_read_that_finds_it(self):
        # Review of PR #3: the reply found was an error, but a second read
        # (after newer messages pushed it out) only saw good ones and passed.
        # Now the read that finds the reply is the one checked.
        r = run([msg(1, "Provider error"), msg(2, self.answer)], self.answer)
        self.assertEqual((r.returncode, r.stdout), (1, ""))
        self.assertIn("Provider error", r.stderr)

    def test_error_after_good_reply_fails(self):
        self.assertEqual(run([msg(1, self.answer), msg(2, "Provider error")], self.answer).returncode, 1)

    def test_other_authors_and_kinds_are_ignored(self):
        r = run([msg(0, "noise", OTHER), msg(1, "status", kind=1), msg(2, self.answer)], self.answer)
        self.assertEqual((r.returncode, r.stdout), (0, f"e2 {self.answer}\n"))

    def test_empty_expectation_is_still_checked(self):
        self.assertEqual(run([msg(1, self.answer)], "").returncode, 1)

    def test_unset_accepts_any_reply(self):
        r = run({"messages": [msg(1, "line one\nline two")]})
        self.assertEqual((r.returncode, r.stdout), (0, "e1 line one line two\n"))


if __name__ == "__main__":
    unittest.main()
