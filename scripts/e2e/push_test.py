#!/usr/bin/env python3
"""Notifications from JMAP push: subscriptions to whats_new checkpoints (static-mode server).

Covers resources/subscribe with the session's GET stream (2025-06-18) and subscriptions/listen
(2026-07-28): a delivery notifies within seconds and whats_new then reports it; changes that bring
nothing new notify no one; a burst notifies once or twice; after Stalwart restarts, mail delivered
right away still notifies, and so does the next delivery; a notification sent while the GET stream
is closed arrives when it opens.
"""
import json, queue, subprocess, sys, threading, time, urllib.request
sys.path.insert(0, '.')
import jm
from mcp import Mcp, text

URL, TOKEN = "http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef"
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
UPDATED = "notifications/resources/updated"


def open_stream(m, method="GET", msg=None):
    """A long-lived SSE response: the session's GET stream, or a subscriptions/listen request."""
    data = json.dumps(msg).encode() if msg else None
    r = urllib.request.Request(m.url, data=data, method=method)
    r.add_header("Authorization", "Bearer " + TOKEN)
    r.add_header("Accept", "text/event-stream" if method == "GET" else "application/json, text/event-stream")
    r.add_header("MCP-Protocol-Version", m.version)
    if msg:
        r.add_header("Content-Type", "application/json")
        r.add_header("Mcp-Method", msg["method"])
    if m.session:
        r.add_header("Mcp-Session-Id", m.session)
    resp = opener.open(r, timeout=600)
    q = queue.Queue()

    def run():
        try:
            for ev in m.sse(resp):
                q.put(ev)
        except Exception as e:  # noqa: BLE001
            q.put({"closed": repr(e)})
        q.put({"closed": "eof"})
    threading.Thread(target=run, daemon=True).start()
    return q


def updates(q, uri, secs):
    """Resource-updated notifications for uri within secs."""
    end, got = time.time() + secs, []
    while time.time() < end:
        try:
            ev = q.get(timeout=max(0.05, end - time.time()))
        except queue.Empty:
            break
        assert "closed" not in ev, f"notification stream closed: {ev}"
        if ev.get("method") == UPDATED and ev["params"]["uri"] == uri:
            got.append(time.time())
    return got


def expect(q, uri, secs, what):
    t0, end = time.time(), time.time() + secs
    while time.time() < end:
        try:
            ev = q.get(timeout=max(0.05, end - time.time()))
        except queue.Empty:
            break
        assert "closed" not in ev, f"notification stream closed: {ev}"
        if ev.get("method") == UPDATED and ev["params"]["uri"] == uri:
            print(f"  notified ({what}) after {time.time() - t0:.1f}s")
            return
    raise AssertionError(f"no notification within {secs}s: {what}")


def quiet(q, uri, secs, what):
    got = updates(q, uri, secs)
    assert not got, f"unexpected notification: {what}"
    print(f"  quiet ({what})")


def smtp_port():
    """The SMTP port published for Stalwart, which changes when its container restarts."""
    jm.cfg["smtp"] = subprocess.run(["docker", "port", "jmap-rmcp-test", "25"], check=True,
                                    capture_output=True, text=True).stdout.splitlines()[0]


smtp_port()
m = Mcp(URL, TOKEN)
info = m.init()
assert info["capabilities"]["resources"].get("subscribe") is True, info["capabilities"]
templates = m.request("resources/templates/list")["resourceTemplates"]
assert any(t["uriTemplate"].startswith("jmap-mcp://changes/") for t in templates), templates


def news(cp, handle=True):
    r = json.loads(text(m.call("whats_new", {"checkpoint": cp})))
    if handle and r.get("token"):
        h = m.call("mark_handled", {"checkpoint": cp, "token": r["token"]})
        assert not h.get("isError"), text(h)
    return r


def subjects(r):
    return [e.get("subject") for e in r.get("emails", [])]


def read(uri):
    return json.loads(m.request("resources/read", {"uri": uri})["contents"][0]["text"])


# A checkpoint with everything so far handled.
CP = "push-test"
URI = "jmap-mcp://changes/" + CP
for _ in range(20):  # earlier tests leave more than one page of mail
    if news(CP).get("nothing_new"):
        break
    time.sleep(0.5)
else:
    raise AssertionError("checkpoint not settled")
assert read(URI)["new_items"] == 0

# Subscribe with the GET stream open: nothing is waiting, so nothing is sent.
q = open_stream(m)
time.sleep(0.5)
m.request("resources/subscribe", {"uri": URI})
print("subscribed (resources/subscribe)")
quiet(q, URI, 4, "nothing new at subscription")

# A change that brings nothing new: marking an old email read.
old = json.loads(text(m.call("search_emails", {"limit": 1})))
old_id = old["emails"][0]["id"]
for flag in (True, False):
    r = m.call("update_emails", {"ids": [old_id], "flagged": flag})
    assert not r.get("isError"), text(r)
quiet(q, URI, 6, "flag changes")

# A delivery notifies, and whats_new reports it.
jm.deliver("carol@example.org", "Push one")
expect(q, URI, 20, "delivery")
assert read(URI)["new_items"] >= 1
r = news(CP)
assert "Push one" in subjects(r), r
quiet(q, URI, 4, "after handling")

# A burst notifies once (or twice if delivery is slow), and nothing is missed.
for i in range(3):
    jm.deliver("carol@example.org", f"Burst {i}")
got = updates(q, URI, 20)
print(f"  burst of 3: {len(got)} notification(s)")
assert 1 <= len(got) <= 2, got
assert {f"Burst {i}" for i in range(3)} <= set(subjects(news(CP)))

# Restart Stalwart: the event source drops. Mail delivered as soon as Stalwart is back, possibly
# before the event source reconnects, still notifies (reconnecting counts as a possible change).
print("restarting Stalwart")
subprocess.run(["docker", "restart", "jmap-rmcp-test"], check=True, capture_output=True)
smtp_port()
end = time.time() + 120
while True:
    try:
        jm.deliver("carol@example.org", "Push during restart")
        break
    except Exception:  # noqa: BLE001 - the server is still starting
        if time.time() > end:
            raise
        time.sleep(1)
expect(q, URI, 120, "delivery right after the restart")
assert "Push during restart" in subjects(news(CP))
jm.deliver("carol@example.org", "Push after restart")
expect(q, URI, 30, "delivery after reconnecting")
assert "Push after restart" in subjects(news(CP))

# After unsubscribing, nothing more.
m.request("resources/unsubscribe", {"uri": URI})
jm.deliver("carol@example.org", "Push unsubscribed")
quiet(q, URI, 8, "after unsubscribe")
news(CP)

# A notification sent while the session has no GET stream open arrives once it opens.
m3 = Mcp(URL, TOKEN)
m3.init()
m3.request("resources/subscribe", {"uri": URI})
time.sleep(4)
jm.deliver("carol@example.org", "Push while closed")
time.sleep(8)
q3 = open_stream(m3)
expect(q3, URI, 5, "kept while the GET stream was closed")
assert "Push while closed" in subjects(news(CP))

# Protocol 2026-07-28: subscriptions/listen. A checkpoint not used yet has the last day's mail
# waiting, so it notifies at once; whats_new then settles it and the next delivery notifies.
m2 = Mcp(URL, TOKEN, version="2026-07-28")
CP2 = "push-listen"
URI2 = f"jmap-mcp://changes/{CP2}?include=mail"
META = {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "push-test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {}}
q2 = open_stream(m2, "POST", {"jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen",
                              "params": {"notifications": {"resourceSubscriptions": [URI2, "jmap-mcp://nope"]},
                                         "_meta": META}})
ack = q2.get(timeout=10)
assert ack.get("method") == "notifications/subscriptions/acknowledged", ack
assert ack["params"]["notifications"].get("resourceSubscriptions") == [URI2], ack
print("subscribed (subscriptions/listen)")
expect(q2, URI2, 15, "mail waiting at subscription")
while not news(CP2).get("nothing_new"):
    pass
quiet(q2, URI2, 4, "after handling")
jm.deliver("carol@example.org", "Push listen")
expect(q2, URI2, 20, "delivery")
assert "Push listen" in subjects(news(CP2))
print("push_test ok")
