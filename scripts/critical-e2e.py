#!/usr/bin/env python3
"""What a Hive server must never get wrong, checked on a real running one:
signing in, pairing, messages, threads, mentions, and coming back after part
of the server, or an agent's network, goes away.

    scripts/critical-e2e.py <server-url> <owner-sk-file> [words from a check's name]

Run it on the server's own machine after scripts/gate1-e2e.sh, which claims
the server, adds the hosted agent and saves the owner's key. It restarts the
relay, hive-api and the database, so use a throwaway server only. The agent
must answer with the mock model (tools/mock-provider.py).

Needs: hivectl (tools/hivectl) on PATH, docker, python3.
"""
import base64
import json
import os
import re
import subprocess
import sys
import time
import traceback
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SERVER = sys.argv[1].rstrip("/")
OWNER_SK = Path(sys.argv[2]).read_text().strip()
ONLY = " ".join(sys.argv[3:]).lower()
RELAY = re.sub("^http", "ws", SERVER)
HOST = SERVER.split("://")[1].split("/")[0].rsplit(":", 1)[0]
SPRIG = re.search(r"AGENTD_AGENT_IMAGE: (\S+)", (ROOT / "compose.yml").read_text())[1]
ANSWER = subprocess.check_output([sys.executable, str(ROOT / "tools/mock-provider.py"), "--answer"], text=True).strip()


def run(*args, **kwargs):
    done = subprocess.run(args, text=True, capture_output=True, cwd=ROOT, **kwargs)
    if done.returncode:
        raise RuntimeError(f"{args[0]} {args[1]} … exited {done.returncode}: {(done.stderr or done.stdout)[-600:]}")
    return done.stdout.strip()


def compose(*args):
    return run("docker", "compose", *args)


def key():
    secret, public = run("hivectl", "keygen").split()
    return secret, public


OWNER = run("hivectl", "pubkey", OWNER_SK)


class Answer:
    def __init__(self, status, headers, body):
        self.status, self.headers, self.body = status, headers, body
        try:
            self.json = json.loads(body)
        except ValueError:
            self.json = None

    def ok(self):
        assert self.status == 200, f"HTTP {self.status}: {self.body[:300]}"
        return self.json


def http(method, path, body=None, headers=None, timeout=40):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(SERVER + path, data=data, method=method, headers=headers or {})
    if data is not None:
        request.add_header("content-type", "application/json")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=timeout) as reply:
            return Answer(reply.status, reply.headers, reply.read().decode())
    except urllib.error.HTTPError as error:
        return Answer(error.code, error.headers, error.read().decode())


def signed(method, path, body=None, sk=OWNER_SK):
    """One request signed with the owner's key, as the phone apps send it."""
    text = [] if body is None else [json.dumps(body)]
    event = run("hivectl", "event", sk, method, SERVER + path, *text)
    return http(method, path, body, {"authorization": "Nostr " + base64.b64encode(event.encode()).decode()})


def until(what, check, seconds=30, every=0.5):
    """Wait for check() to give something true; an error counts as not yet."""
    end, last = time.time() + seconds, None
    while True:
        try:
            value = check()
            if value:
                return value
            last = value
        except (AssertionError, OSError, RuntimeError, KeyError, TypeError) as error:
            last = error
        if time.time() > end:
            raise AssertionError(f"not within {seconds} s: {what} (last: {last!r})")
        time.sleep(every)


class Person:
    """Someone using the buzz command line, as a phone or an agent would."""

    def __init__(self, sk, pubkey, tag=None):
        self.sk, self.pubkey, self.tag = sk, pubkey, tag

    def buzz(self, *args, text=None):
        host = [] if re.fullmatch(r"[0-9.]+", HOST) else ["--add-host", f"{HOST}:host-gateway"]
        tag = ["-e", f"BUZZ_AUTH_TAG={self.tag}"] if self.tag else []
        return json.loads(run("docker", "run", "--rm", "-i", *host, *tag, "-e", f"BUZZ_PRIVATE_KEY={self.sk}",
                              "-e", f"BUZZ_RELAY_URL={RELAY}", "--entrypoint", "buzz", SPRIG, *args, input=text))

    def say(self, text, thread=None, mention=None):
        # Message times are whole seconds, and messages of the same second have
        # no fixed order: give each its own.
        time.sleep(1 - time.time() % 1)
        reply = ["--reply-to", thread] if thread else []
        to = ["--mention", mention] if mention else []
        sent = self.buzz("messages", "send", "--channel", CHANNEL, *reply, *to, "--content", "-", text=text)
        assert sent.get("accepted", True), sent
        return sent["event_id"]


owner = Person(OWNER_SK, OWNER)


def session():
    """Sign in as a browser does; returns the headers of the signed-in page."""
    event = json.loads(run("hivectl", "event", OWNER_SK, "POST", SERVER + "/api/auth/session"))
    reply = http("POST", "/api/auth/session", {"event": event}, {"x-buzz-triage": "1"})
    assert reply.ok()["signedIn"] is True
    cookie = reply.headers["set-cookie"]
    assert "httponly" in cookie.lower(), "scripts must not be able to read the session cookie"
    return {"cookie": cookie.split(";")[0], "x-buzz-triage": "1"}, event


def pair(label, scope):
    """Pair a device; returns its request headers and its id."""
    started = http("POST", "/api/auth/device", {"action": "start", "label": label}, {"x-buzz-triage": "1"}).ok()
    poll = lambda: http("POST", "/api/auth/device", {"action": "poll", "deviceCode": started["deviceCode"]},
                        {"x-buzz-triage": "1"}).ok()
    assert poll()["status"] == "pending"
    shown = signed("GET", "/api/auth/devices?pair=" + started["userCode"]).ok()
    assert shown["pending"]["label"] == label, "the owner sees which device is asking"
    signed("POST", "/api/auth/devices", {"action": "approve", "userCode": started["userCode"], "scope": scope}).ok()
    approved = poll()
    assert approved["status"] == "approved" and approved["scope"] == scope, approved
    assert poll()["status"] == "expired", "the token is handed out once"
    headers = {"authorization": "Device " + approved["token"], "x-buzz-triage": "1"}
    return headers, http("GET", "/api/auth/device", None, headers).ok()["id"]


def inbox(headers=None):
    """The inbox as the apps read it: they ask what changed first, and the
    server otherwise gives out the same inbox for five seconds."""
    http("GET", "/api/changes", None, headers or phone).ok()
    return http("GET", "/api/triage", None, headers or phone).ok()


def row(root, headers=None):
    return next((t for t in inbox(headers)["threads"] if t["rootId"] == root), None)


def events(root):
    return http("GET", "/api/triage/thread?root=" + root, None, phone).ok()["events"]


def settle(root, headers):
    now = row(root)
    return http("POST", "/api/triage", {"action": "settle", "items": [
        {"rootId": root, "upTo": now["lastId"], "upToAt": now["lastAt"]}]}, headers)


def answered(root, seconds=90):
    """The hosted agent's answer, in the thread it was asked in."""
    return until("the agent answers in the thread", lambda: [
        e for e in events(root) if e["pubkey"] == AGENT and e["content"].strip() == ANSWER], seconds)


def server_is_back():
    until("the server answers reads again", inbox, 90)


CHECKS = []


def check(name):
    return lambda fn: CHECKS.append((name, fn))


@check("a browser signs in with the owner's key and signs out")
def _():
    stranger, _ = key()
    event = json.loads(run("hivectl", "event", stranger, "POST", SERVER + "/api/auth/session"))
    assert http("POST", "/api/auth/session", {"event": event}, {"x-buzz-triage": "1"}).status == 401, "someone else's key"
    page, used = session()
    assert http("POST", "/api/auth/session", {"event": used}, {"x-buzz-triage": "1"}).status == 401, "a sign-in works once"
    assert http("GET", "/api/auth/session", None, page).ok()["signedIn"] is True
    inbox(page)
    only_cookie = {"cookie": page["cookie"]}
    wake = {"action": "wake", "rootIds": ["0" * 64]}
    assert http("POST", "/api/triage", wake, only_cookie).status == 403, "another site cannot write with the cookie"
    http("POST", "/api/triage", wake, page).ok()
    http("DELETE", "/api/auth/session", None, page).ok()
    assert http("GET", "/api/auth/session", None, page).ok()["signedIn"] is False
    assert http("GET", "/api/triage", None, page).status == 401, "the old cookie is dead"
    assert http("POST", "/api/triage", wake, page).status == 401


@check("a device pairs, stays within what it was allowed, and can be removed")
def _():
    viewer, ident = pair("Kitchen tablet", "view")
    inbox(viewer)
    assert http("POST", "/api/triage", {"action": "wake", "rootIds": ["0" * 64]}, viewer).status == 403
    assert http("GET", "/api/auth/devices", None, viewer).status == 403, "a device cannot manage devices"
    signed("POST", "/api/auth/devices", {"action": "revoke", "id": ident}).ok()
    assert http("GET", "/api/auth/device", None, viewer).ok()["paired"] is False
    assert http("GET", "/api/triage", None, viewer).status == 401


@check("only the owner's devices can register for notifications")
def _():
    body = {"token": "ab" * 32, "environment": "sandbox", "deviceName": "Test phone"}
    assert http("POST", "/api/push/register", body).status == 401
    assert http("POST", "/api/push/register", body, phone).ok()["ok"] is True
    assert http("POST", "/api/push/unregister", {"token": body["token"]}).status == 401
    assert http("POST", "/api/push/unregister", {"token": body["token"]}, phone).ok()["removed"] is True


@check("a message wakes waiting devices, and replies stay in their own thread")
def _():
    seen = http("GET", "/api/changes", None, phone).ok()
    with ThreadPoolExecutor(1) as waiting:  # held open until something happens
        told = waiting.submit(lambda: http("GET", "/api/changes?cursor=" + seen["cursor"], None, phone).ok())
        time.sleep(1)
        assert not told.done(), "nothing has happened yet"
        first = teammate.say("First subject")
        assert told.result(10)["dataCursor"] != seen["dataCursor"], "told about the message"
    second = teammate.say("Second subject")
    reply = owner.say("Answer to the first", first)
    nested = teammate.say("Answer to the answer", reply)
    until("both replies show", lambda: len(events(first)) == 3)
    shown = [(e["id"], e["content"].strip()) for e in events(first)]
    assert shown == [(first, "First subject"), (reply, "Answer to the first"), (nested, "Answer to the answer")], shown
    assert [e["id"] for e in events(second)] == [second]
    assert row(first)["count"] == 3 and row(first)["lastId"] == nested, row(first)
    assert not [t for t in inbox()["threads"] if t["rootId"] in (reply, nested)], "a reply is not a thread of its own"


@check("a mention needs the owner until settled, and a new one brings it back")
def _():
    root = teammate.say("Background work")
    until("the thread shows", lambda: row(root)["status"] == "in_flight")
    count = inbox()["needsYou"]
    mention = teammate.say("Can you look?", root, OWNER)
    until("it needs the owner", lambda: row(root)["status"] == "needs_you")
    assert inbox()["needsYou"] == count + 1
    assert [e["mentionsOwner"] for e in events(root)] == [False, True]
    settle(root, phone).ok()
    assert row(root)["status"] == "settled" and row(root)["mentionLastId"] == mention
    teammate.say("Just a note", root)
    until("a note does not reopen it", lambda: row(root)["warm"] and row(root)["status"] == "settled")
    teammate.say("One more thing", root, OWNER)
    until("a new mention reopens it", lambda: row(root)["status"] == "needs_you")
    owner.say("Answered", root)
    until("answering clears it", lambda: row(root)["status"] == "in_flight")


@check("the agent answers each request in its own thread")
def _():
    one = owner.say("What is 2 plus 3?", None, AGENT)
    two = owner.say("And again: what is 2 plus 3?", None, AGENT)
    for root in (one, two):
        answered(root)
    time.sleep(3)
    for root in (one, two):
        assert len(events(root)) == 2, [e["content"] for e in events(root)]


@check("an agent that lost its network answers what it missed")
def _():
    box = run("docker", "ps", "-q", "--filter", "label=hive.agent").split()
    assert len(box) == 1, "one hosted agent is running"
    network = list(json.loads(run("docker", "inspect", box[0]))[0]["NetworkSettings"]["Networks"])[0]
    run("docker", "network", "disconnect", network, box[0])
    try:
        root = owner.say("Sent while you were away: what is 2 plus 3?", None, AGENT)
        time.sleep(20)
        assert len(events(root)) == 1
    finally:
        run("docker", "network", "connect", network, box[0])
    answered(root, 180)
    time.sleep(3)
    assert len(events(root)) == 2, "it answers once"


@check("messages and agents carry on after the relay restarts")
def _():
    root = owner.say("Before the restart")
    compose("restart", "relay")
    until("the relay takes messages again", lambda: owner.say("After the restart", root), 90, 2)
    until("both show", lambda: len(events(root)) >= 2)
    shown = [e["content"].strip() for e in events(root)]
    assert shown[0] == "Before the restart" and set(shown[1:]) == {"After the restart"}, shown
    answered(owner.say("Still there? What is 2 plus 3?", None, AGENT), 180)


@check("sign-ins, devices and settled threads survive a hive-api restart")
def _():
    page, _ = session()
    root = teammate.say("Settle me", None, OWNER)
    until("it needs the owner", lambda: row(root)["status"] == "needs_you")
    settle(root, page).ok()
    compose("restart", "hive-api")
    server_is_back()
    assert http("GET", "/api/auth/session", None, page).ok()["signedIn"] is True
    assert row(root, page)["status"] == "settled" and row(root)["status"] == "settled"


@check("everything recovers after the database restarts")
def _():
    compose("restart", "postgres")
    server_is_back()
    root = until("the relay takes messages again", lambda: teammate.say("Database is back", None, OWNER), 90, 2)
    until("it shows and needs the owner", lambda: row(root)["status"] == "needs_you")
    answered(owner.say("And you? What is 2 plus 3?", None, AGENT), 180)


# What the checks share: a paired phone, a project, its hosted agent, and a
# teammate (a second agent of the owner's, driven by this script).
phone, _ = pair("Test phone", "triage")
AGENT = signed("GET", "/api/hosted/agents").ok()["agents"][0]["pubkey"]
CHANNEL = owner.buzz("channels", "create", "--name", f"critical-{os.getpid()}", "--type", "stream", "--visibility", "private")["channel_id"]
secret, public = key()
teammate = Person(secret, public, run("hivectl", "auth-tag", OWNER_SK, public))
for member in (AGENT, teammate.pubkey):
    owner.buzz("channels", "add-member", "--channel", CHANNEL, "--pubkey", member, "--role", "bot")
time.sleep(5)  # the agent joins the new project

failed = ran = 0
for name, fn in CHECKS:
    if ONLY not in name:
        continue
    ran, started = ran + 1, time.time()
    try:
        fn()
        print(f"ok {name} ({time.time() - started:.0f} s)", flush=True)
    except Exception as error:  # one broken part must not hide the others
        failed += 1
        print(f"FAILED {name} ({time.time() - started:.0f} s): {error}", flush=True)
        traceback.print_exc()
print(f"{ran - failed} of {ran} passed")
sys.exit(1 if failed or not ran else 0)
