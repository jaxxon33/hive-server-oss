#!/usr/bin/env python3
"""Find the agent's reply in `buzz messages get` output, for gate1-e2e.sh.

    buzz messages get ... | scripts/gate1_reply.py <agent-pubkey>

Prints "<event-id> <content on one line>" for the agent's first message, or
nothing if it has not replied yet. With E2E_EXPECT_REPLY set, every agent
message in this same read must be exactly that text (no trimming), or it
exits 1 with what it wanted and what it got.
"""
import json
import os
import sys


def main():
    agent = sys.argv[1]
    d = json.load(sys.stdin)
    d = d if isinstance(d, list) else d.get("messages", d)
    replies = [e for e in d if e["pubkey"] == agent and e["kind"] == 9]
    if not replies:
        return
    if "E2E_EXPECT_REPLY" in os.environ:
        want = os.environ["E2E_EXPECT_REPLY"]
        for e in replies:
            if e["content"] != want:
                sys.exit(f"reply {e['id']} is not the expected text\n"
                         f"  want: {want!r}\n  got:  {e['content']!r}")
        print(f"{len(replies)} agent message(s), all exactly {want!r}", file=sys.stderr)
    print(replies[0]["id"] + " " + replies[0]["content"].replace("\n", " "))


if __name__ == "__main__":
    main()
