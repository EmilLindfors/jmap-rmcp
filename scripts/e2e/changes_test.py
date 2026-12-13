#!/usr/bin/env python3
"""whats_new / mark_handled against the static-mode server: new mail (drafts and sent mail left out),
at-least-once delivery, paging, a checkpoint that follows one mailbox, and calendar and contact changes."""
import base64, json, ssl, sys, time, urllib.request
from datetime import datetime, timezone

sys.path.insert(0, '.')
from mcp import Mcp, text

cfg = json.load(open('stalwart.json'))
BASE, USER, PW = "https://127.0.0.1", cfg["email"], cfg["password"]
ctx = ssl.create_default_context(); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=ctx))


def raw(url, body=None, ctype="application/json"):
    r = urllib.request.Request(url, data=body, method="POST" if body is not None else "GET")
    r.add_header("Authorization", "Basic " + base64.b64encode(f"{USER}:{PW}".encode()).decode())
    r.add_header("Host", "mail.example.test")
    if body is not None:
        r.add_header("Content-Type", ctype)
    with opener.open(r, timeout=20) as resp:
        return json.loads(resp.read())


def jmap(calls):
    body = {"using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"], "methodCalls": calls}
    return raw(BASE + "/jmap/", json.dumps(body).encode())["methodResponses"]


acct = raw(BASE + "/jmap/session")["primaryAccounts"]["urn:ietf:params:jmap:mail"]
boxes = {m["role"] or m["name"]: m["id"] for m in jmap([["Mailbox/get", {"accountId": acct}, "m"]])[0][1]["list"]}
n = 0


def seed(subject, box="inbox", keywords=None, attach_ics=False):
    global n
    n += 1
    if attach_ics:
        cal = ("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nMETHOD:PUBLISH\r\nBEGIN:VEVENT\r\n"
               f"UID:wn-{n}-{time.time()}@example\r\nDTSTAMP:20261201T000000Z\r\nDTSTART:20270105T090000Z\r\nDTEND:20270105T100000Z\r\n"
               f"SUMMARY:{subject}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
        body = ("Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nSee attached.\r\n"
                "--b\r\nContent-Type: text/calendar; method=PUBLISH; name=\"booking.ics\"\r\n"
                "Content-Disposition: attachment; filename=\"booking.ics\"\r\n\r\n" + cal + "--b--\r\n")
    else:
        body = "Content-Type: text/plain\r\n\r\nHello.\r\n"
    msg = (f"From: Sender <sender{n}@example.org>\r\nTo: {USER}\r\nSubject: {subject}\r\n"
           f"Message-ID: <wn{n}.{time.time()}@example.org>\r\nMIME-Version: 1.0\r\n" + body)
    up = raw(f"{BASE}/jmap/upload/{acct}/", msg.encode(), "message/rfc822")
    e = {"blobId": up["blobId"], "mailboxIds": {boxes[box]: True}}
    if keywords:
        e["keywords"] = {k: True for k in keywords}
    r = jmap([["Email/import", {"accountId": acct, "emails": {"0": e}}, "i"]])
    return r[0][1]["created"]["0"]["id"]


m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef")
m.init()


def c(name, args=None, ok=True):
    r = m.call(name, args or {})
    t = text(r)
    print("==", name, json.dumps(args or {})[:150], "error=%s" % r.get("isError"))
    print(t[:600])
    assert bool(r.get("isError")) != ok, t
    return json.loads(t) if ok else t


def subjects(r):
    return [e["subject"] for e in r.get("emails", [])]


RUN = str(int(time.time()))  # names unique per run, so the test can run again on the same server
# Received times have whole seconds and "since" includes its second: start after mail seeded before.
time.sleep(1.1)
now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

# A first check starting now: nothing yet.
r = c("whats_new", {"checkpoint": "wn" + RUN, "first_check_since": now})
assert r.get("first_check") and r.get("nothing_new"), r

# New inbox mail is reported; drafts and sent mail are not.
seed("Your booking QQ1", attach_ics=True)
seed("Dinner on Friday?")
seed("draft reply", box="drafts", keywords=["$draft"])
seed("sent by me", box="sent", keywords=["$seen"])
r = c("whats_new", {"checkpoint": "wn" + RUN})
assert subjects(r) == ["Your booking QQ1", "Dinner on Friday?"], r
assert r["emails"][0]["importable"] == ["calendar"] and "importable" not in r["emails"][1], r
token1 = r["token"]

# Not marked handled yet: reported again, with a new token; the old one no longer works.
r = c("whats_new", {"checkpoint": "wn" + RUN})
assert subjects(r) == ["Your booking QQ1", "Dinner on Friday?"], r
token2 = r["token"]
assert token2 != token1
c("mark_handled", {"checkpoint": "wn" + RUN, "token": token1}, ok=False)

# The agent's run: import the booking, then mark everything handled.
imp = c("import_from_email", {"email_id": r["emails"][0]["id"]})
assert imp["results"][0]["action"] == "created", imp
r = c("mark_handled", {"checkpoint": "wn" + RUN, "token": token2})
assert r["handled"] == 2, r
c("mark_handled", {"checkpoint": "wn" + RUN, "token": token2}, ok=False)
r = c("whats_new", {"checkpoint": "wn" + RUN})
assert r.get("nothing_new") and "first_check" not in r, r

# Paging: more than the limit.
for s in ("one", "two", "three"):
    seed(s)
r = c("whats_new", {"checkpoint": "wn" + RUN, "limit": 2})
assert subjects(r) == ["one", "two"] and r["more_emails"] == 1, r
c("mark_handled", {"checkpoint": "wn" + RUN, "token": r["token"]})
r = c("whats_new", {"checkpoint": "wn" + RUN, "limit": 2})
assert subjects(r) == ["three"] and "more_emails" not in r, r
c("mark_handled", {"checkpoint": "wn" + RUN, "token": r["token"]})
assert c("whats_new", {"checkpoint": "wn" + RUN}).get("nothing_new")

# Other checkpoints keep their own place.
r = c("whats_new", {"checkpoint": "other" + RUN, "first_check_since": now})
assert subjects(r) == ["Your booking QQ1", "Dinner on Friday?", "one", "two", "three"], r

# A checkpoint following one mailbox: arrivals and moves count, flag changes do not.
FOLDER = "To calendar " + RUN
c("create_folder", {"name": FOLDER})
boxes[FOLDER] = jmap([["Mailbox/query", {"accountId": acct, "filter": {"name": FOLDER}}, "q"]])[0][1]["ids"][0]
old = seed("old mail already in inbox")
r = c("whats_new", {"checkpoint": "bookings" + RUN, "mailbox": FOLDER, "first_check_since": now})
assert r.get("nothing_new"), r
seed("Train ticket", box=FOLDER, attach_ics=True)
jmap([["Email/set", {"accountId": acct, "update": {old: {"mailboxIds": {boxes[FOLDER]: True}}}}, "s"]])
r = c("whats_new", {"checkpoint": "bookings" + RUN, "mailbox": FOLDER})
assert sorted(subjects(r)) == ["Train ticket", "old mail already in inbox"], r
c("mark_handled", {"checkpoint": "bookings" + RUN, "token": r["token"]})
jmap([["Email/set", {"accountId": acct, "update": {old: {"keywords/$flagged": True}}}, "s"]])
seed("not in the folder")
assert c("whats_new", {"checkpoint": "bookings" + RUN, "mailbox": FOLDER}).get("nothing_new")
t = c("whats_new", {"checkpoint": "bookings" + RUN}, ok=False)
assert "follows the mailbox " + FOLDER in t, t

# Calendar and contacts: the first check starts from now, then changes are reported.
r = c("whats_new", {"checkpoint": "pim" + RUN, "include": ["calendar", "contacts"]})
assert r.get("nothing_new") and len(r["notes"]) == 2, r
ev = c("create_event", {"title": "Dentist", "start": "2027-01-20T14:00", "duration": "PT45M", "time_zone": "Europe/Oslo"})["event"]
ct = c("create_contact", {"full_name": "Wendy New", "emails": [{"address": "wendy@example.org"}]})["contact"]
r = c("whats_new", {"checkpoint": "pim" + RUN, "include": ["calendar", "contacts"]})
assert [e["title"] for e in r["events"]] == ["Dentist"] and [k["name"] for k in r["contacts"]] == ["Wendy New"], r
assert "emails" not in r, r
c("mark_handled", {"checkpoint": "pim" + RUN, "token": r["token"]})
c("update_event", {"id": ev["id"], "start": "2027-01-20T15:00"})
r = c("whats_new", {"checkpoint": "pim" + RUN, "include": ["calendar", "contacts"]})
assert [e["start"] for e in r["events"]] == ["2027-01-20T15:00"] and r["contacts"] == [], r
c("mark_handled", {"checkpoint": "pim" + RUN, "token": r["token"]})
c("delete_event", {"ids": [ev["id"]], "confirm": True})
c("delete_contact", {"ids": [ct["id"]], "confirm": True})
r = c("whats_new", {"checkpoint": "pim" + RUN, "include": ["calendar", "contacts"]})
assert r["removed_events"] == [ev["id"]] and r["removed_contacts"] == [ct["id"]] and r["events"] == [], r
c("mark_handled", {"checkpoint": "pim" + RUN, "token": r["token"]})
assert c("whats_new", {"checkpoint": "pim" + RUN, "include": ["calendar", "contacts"]}).get("nothing_new")

# Bad input.
c("whats_new", {"checkpoint": "no spaces"}, ok=False)
c("whats_new", {"include": ["tasks"]}, ok=False)
print("changes_test: ok")
