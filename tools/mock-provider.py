#!/usr/bin/env python3
"""Mock OpenAI-compatible model provider for scripts/gate1-e2e.sh.

Runs Gate 1 without a real model, and with a reply the test can check
exactly. On the first turn it calls the agent's shell tool to post ANSWER
with `buzz messages send` to the channel named in the request, in the thread
the request says to reply in; once that tool call has a result, it ends the
turn with ANSWER as plain text. Later messages in the same session are
answered the same way.

    tools/mock-provider.py <port> [log-file]   serve on 0.0.0.0:<port>
    tools/mock-provider.py --answer            print the fixed answer

Then, on a fresh server:

    E2E_EXPECT_REPLY="$(tools/mock-provider.py --answer)" \\
      scripts/gate1-e2e.sh http://<server> <claim-code> http://<this-host>:<port>/v1 mock-model

Non-streaming only. Every request and reply is appended to the log file
(default mock-provider.log) as one JSON line.
"""
import json
import re
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ANSWER = "MOCK-REPLY-7f3a: 2 plus 3 is 5."
REPLY_TO = re.compile(r"--reply-to ([0-9a-f]{64})")
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
LOG = "mock-provider.log"


def log(obj):
    with open(LOG, "a") as f:
        f.write(json.dumps(obj) + "\n")


def text_of(m):
    c = m.get("content")
    if isinstance(c, list):
        return " ".join(p.get("text", "") for p in c if isinstance(p, dict))
    return c or ""


def reply_for(msgs, tools):
    """The assistant message for this request, and its finish reason."""
    shell = next((t for t in tools if t and t.endswith("__shell")), None)
    asked = max((i for i, m in enumerate(msgs) if m.get("role") == "user"), default=0)
    done = any(m.get("role") == "tool" for m in msgs[asked:])
    if shell and not done:
        user = " ".join(text_of(m) for m in msgs if m.get("role") == "user")
        rest = " ".join(text_of(m) for m in msgs if m.get("role") == "system")
        chans = UUID.findall(user) or UUID.findall(rest)
        if chans:
            thread = REPLY_TO.findall(user)
            reply = f" --reply-to {thread[-1]}" if thread else ""
            cmd = f"buzz messages send --channel {chans[-1]}{reply} --content '{ANSWER}'"
            call = {"id": "call_mock_1", "type": "function",
                    "function": {"name": shell, "arguments": json.dumps({"command": cmd})}}
            return {"role": "assistant", "content": None, "tool_calls": [call]}, "tool_calls"
    return {"role": "assistant", "content": ANSWER}, "stop"


class Handler(BaseHTTPRequestHandler):
    def _send(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        log({"t": time.time(), "method": "GET", "path": self.path})
        self._send(200, {"object": "list",
                         "data": [{"id": "mock-model", "object": "model", "owned_by": "mock"}]})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        msgs = body.get("messages", [])
        tools = [t.get("function", {}).get("name") for t in body.get("tools", [])]
        log({"t": time.time(), "path": self.path, "model": body.get("model"),
             "stream": body.get("stream"), "tools": tools, "messages": msgs})
        if not self.path.endswith("/chat/completions"):
            return self._send(404, {"error": {"message": "mock: unknown path"}})
        msg, finish = reply_for(msgs, tools)
        log({"t": time.time(), "reply": msg})
        self._send(200, {"id": "chatcmpl-mock", "object": "chat.completion",
                         "created": int(time.time()), "model": body.get("model"),
                         "choices": [{"index": 0, "message": msg, "finish_reason": finish}],
                         "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}})

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    if sys.argv[1:] == ["--answer"]:
        print(ANSWER)
        sys.exit(0)
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    if len(sys.argv) == 3:
        LOG = sys.argv[2]
    ThreadingHTTPServer(("0.0.0.0", int(sys.argv[1])), Handler).serve_forever()
