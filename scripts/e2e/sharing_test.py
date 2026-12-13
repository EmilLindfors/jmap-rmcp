#!/usr/bin/env python3
"""A household calendar: calendars and address books shared between alice (through the MCP server) and
bob (directly over JMAP), invitations both ways with replies, changes and cancellations sent to
participants, free/busy, and notifications."""
import json, sys, time
sys.path.insert(0, '.')
from mcp import Mcp, text
import jm

B = "bob@example.test"
m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef")
m.init({"elicitation": {"form": {}}})
asked = []


def accept(req):
    asked.append(req["params"].get("message", ""))
    return {"action": "accept", "content": {"confirm": True}}


def c(name, args, ok=True):
    r = m.call(name, args, on_request=accept)
    print(f"== {name} {json.dumps(args)[:200]} error={r.get('isError')}\n{text(r)[:1500]}")
    if ok:
        assert not r.get("isError"), f"{name} failed"
    return r


def j(r):
    return json.loads(text(r))


def bob(calls):
    return jm.jmap(calls, B)


def wait(f, what, timeout=15):
    end = time.time() + timeout
    while True:
        v = f()
        if v:
            return v
        if time.time() > end:
            raise AssertionError(f"timed out waiting for {what}")
        time.sleep(0.5)


tools = {t["name"] for t in m.request("tools/list")["tools"]}
assert {"share_calendar", "share_address_book", "respond_to_invitation", "find_free_time", "calendar_notifications"} <= tools
alice_id = jm.account()
bob_id = jm.account(B)
tag = str(time.time_ns())[-6:]

# Nobody has shared anything yet, and directory queries are off: bob cannot be looked up.
if len(jm.session()["accounts"]) == 1:
    r = c("share_calendar", {"with": B, "access": "read"}, ok=False)
    assert r.get("isError") and "directory queries" in text(r), text(r)

# bob shares a Family calendar and a Household address book with alice.
r = bob([["Calendar/set", {"accountId": bob_id, "create": {"f": {"name": f"Family {tag}", "shareWith": {alice_id: {
    "mayReadFreeBusy": True, "mayReadItems": True, "mayWriteAll": True, "mayWriteOwn": True, "mayUpdatePrivate": True, "mayRSVP": True}}}}}, "0"],
         ["AddressBook/set", {"accountId": bob_id, "create": {"h": {"name": f"Household {tag}", "shareWith": {alice_id: {"mayRead": True, "mayWrite": True}}}}}, "1"]])
fam_raw = r[0][1]["created"]["f"]["id"]
cals = j(c("list_calendars", {}))["calendars"]
fam = next(x for x in cals if x["name"] == f"Family {tag}")
assert fam["owner"] == B and fam["id"] == f"{bob_id}/{fam_raw}", fam
assert not fam.get("default")

# alice adds an event to bob's Family calendar: it lands in bob's account.
ev = j(c("create_event", {"calendar": f"Family {tag}", "title": f"School play {tag}", "start": "2027-02-03T17:00", "time_zone": "Europe/Oslo"}))["event"]
assert ev["id"].startswith(f"{bob_id}/"), ev
raw = ev["id"].split("/", 1)[1]
got = bob([["CalendarEvent/get", {"accountId": bob_id, "ids": [raw], "properties": ["title", "calendarIds"]}, "0"]])[0][1]["list"]
assert got and got[0]["title"] == f"School play {tag}" and fam_raw in got[0]["calendarIds"], got
found = wait(lambda: j(c("search_events", {"text": f"School play {tag}", "after": "2027-02-01", "before": "2027-02-10"}))["events"],
             "the event to be indexed")
assert [e["id"] for e in found] == [ev["id"]], found
assert f"Family {tag}" in found[0]["calendars"], found
c("update_event", {"id": ev["id"], "location": "School hall"})
assert j(c("get_event", {"id": ev["id"]}))["location"] == "School hall"
# Without a calendar, the default is alice's own, and duplicates are checked there.
own = j(c("create_event", {"title": f"School play {tag}", "start": "2027-02-03T17:00", "time_zone": "Europe/Oslo"}))
assert own["created"] and "/" not in own["event"]["id"], own
c("delete_event", {"ids": [ev["id"], own["event"]["id"]]})
assert bob([["CalendarEvent/get", {"accountId": bob_id, "ids": [raw]}, "0"]])[0][1]["notFound"] == [raw]

# Shared address book: listed with its owner; contacts created there are bob's.
books = j(c("list_address_books", {}))["address_books"]
hh = next(b for b in books if b["name"] == f"Household {tag}")
assert hh["owner"] == B, hh
k = j(c("create_contact", {"address_book": f"Household {tag}", "full_name": f"Plumber {tag}", "emails": [{"address": f"plumber{tag}@example.org"}]}))
assert k["created"] and k["contact"]["id"].startswith(f"{bob_id}/"), k
hits = j(c("search_contacts", {"text": f"Plumber {tag}"}))["contacts"]
for _ in range(20):
    if hits:
        break
    time.sleep(0.5)
    hits = j(c("search_contacts", {"text": f"Plumber {tag}"}))["contacts"]
assert any(h["id"] == k["contact"]["id"] for h in hits), hits

# Now that bob shares with alice, alice can share back: her calendar and address book.
asked.clear()
s = j(c("share_calendar", {"with": B, "access": "write"}))
assert s["access"] == "write" and asked and B in asked[-1], (s, asked)
assert j(c("share_calendar", {"with": B, "access": "write"})).get("note") == "nothing to change"
mine = next(x for x in j(c("list_calendars", {}))["calendars"] if x.get("default"))
assert mine["shared_with"] == [{"who": B, "principal_id": bob_id, "access": "write"}], mine
bob_sees = wait(lambda: alice_id in jm.session(B)["accounts"], "bob to see alice's calendar")
c("share_address_book", {"with": B, "access": "read"})
assert c("share_calendar", {"calendar": f"Family {tag}", "with": B, "access": "read"}, ok=False).get("isError")

# Free/busy: bob is busy Monday 11 Jan 2027 10:00-12:00 Oslo time.
bcal = next(x["id"] for x in bob([["Calendar/get", {"accountId": bob_id}, "0"]])[0][1]["list"] if x.get("isDefault"))
bob([["CalendarEvent/set", {"accountId": bob_id, "create": {"b": {"calendarIds": {bcal: True}, "title": "Dentist", "start": "2027-01-11T10:00:00",
     "timeZone": "Europe/Oslo", "duration": "PT2H"}}}, "0"]])
free = j(c("find_free_time", {"people": [B], "after": "2027-01-11", "before": "2027-01-12", "hours": "09:00-17:00",
                              "time_zone": "Europe/Oslo", "duration": "PT1H"}))
assert [(f["start"], f["end"]) for f in free["free"]] == [("2027-01-11 09:00 (Mon)", "2027-01-11 10:00 (Mon)"),
                                                          ("2027-01-11 12:00 (Mon)", "2027-01-11 17:00 (Mon)")], free

# alice invites bob: confirmed, then the invitation is in bob's calendar.
asked.clear()
inv = j(c("create_event", {"title": f"Dinner {tag}", "start": "2027-01-15T18:00", "time_zone": "Europe/Oslo", "duration": "PT2H", "invite": [B]}))
assert inv["invitations_sent"] == [B] and asked and B in asked[-1], (inv, asked)


def bob_copy(title):
    r = bob([["CalendarEvent/query", {"accountId": bob_id, "filter": {"text": title}}, "q"],
             ["CalendarEvent/get", {"accountId": bob_id, "#ids": {"resultOf": "q", "name": "CalendarEvent/query", "path": "/ids"}}, "g"]])
    return [e for e in r[1][1]["list"] if not e.get("isOrigin")]


copy = wait(lambda: bob_copy(f"Dinner {tag}"), "bob's invitation")[0]
key = next(k for k, p in copy["participants"].items() if p["calendarAddress"] == f"mailto:{B}")
bob([["CalendarEvent/set", {"accountId": bob_id, "update": {copy["id"]: {f"participants/{key}/participationStatus": "accepted"}}, "sendSchedulingMessages": True}, "0"]])
wait(lambda: f"<{B}> (accepted)" in " ".join(j(c("get_event", {"id": inv["event"]["id"]})).get("participants", [])) or
     f"{B} (accepted)" in " ".join(j(c("get_event", {"id": inv["event"]["id"]})).get("participants", [])), "bob's acceptance")
# alice moves it: bob is told.
asked.clear()
up = j(c("update_event", {"id": inv["event"]["id"], "start": "2027-01-15T19:00"}))
assert up["sent_to"] == [B] and asked, up
wait(lambda: any(e["start"] == "2027-01-15T19:00:00" for e in bob_copy(f"Dinner {tag}")), "bob's copy moved")
# bob cannot be invited twice; carol is added.
up = j(c("update_event", {"id": inv["event"]["id"], "invite": [B, "carol@example.org"]}))
assert "carol@example.org" in up["sent_to"], up
assert "carol@example.org" in json.dumps(j(c("get_event", {"id": inv["event"]["id"]}))["participants"])

# bob invites alice: she answers through the MCP server.
bob([["CalendarEvent/set", {"accountId": bob_id, "sendSchedulingMessages": True, "create": {"i": {"calendarIds": {bcal: True},
     "title": f"Hike {tag}", "start": "2027-01-23T10:00:00", "timeZone": "Europe/Oslo", "duration": "PT4H",
     "organizerCalendarAddress": f"mailto:{B}", "participants": {
        "o": {"@type": "Participant", "calendarAddress": f"mailto:{B}", "roles": {"owner": True, "attendee": True}, "participationStatus": "accepted"},
        "a": {"@type": "Participant", "calendarAddress": f"mailto:{jm.USER}", "roles": {"attendee": True}, "participationStatus": "needs-action", "expectReply": True}}}}}, "0"]])
hike = wait(lambda: j(c("search_events", {"text": f"Hike {tag}", "after": "2027-01-20", "before": "2027-01-30"}))["events"], "alice's invitation")[0]
detail = j(c("get_event", {"id": hike["id"]}))
assert any("needs-action" in p for p in detail["participants"]), detail
assert c("respond_to_invitation", {"id": inv["event"]["id"], "response": "accept"}, ok=False).get("isError")  # her own event
asked.clear()
rs = j(c("respond_to_invitation", {"id": hike["id"], "response": "tentative"}))
assert rs["response"] == "tentative" and rs["reply_sent"] and asked and B in asked[-1], rs


def bob_sees_alice():
    r = bob([["CalendarEvent/query", {"accountId": bob_id, "filter": {"text": f"Hike {tag}"}}, "q"],
             ["CalendarEvent/get", {"accountId": bob_id, "#ids": {"resultOf": "q", "name": "CalendarEvent/query", "path": "/ids"}, "properties": ["participants"]}, "g"]])
    return any(p.get("participationStatus") == "tentative" for e in r[1][1]["list"] for p in e["participants"].values()
               if p["calendarAddress"] == f"mailto:{jm.USER}")


wait(bob_sees_alice, "bob to see alice's answer")

# Notifications: bob's invitation and his shares.
n = j(c("calendar_notifications", {}))
assert any(e["by"] == B and e["type"] == "created" for e in n["event_changes"]), n
assert any(s["kind"] == "calendar" and s["name"] == f"Family {tag}" for s in n["shares"]), n
ids = [e["id"] for e in n["event_changes"]] + [s["id"] for s in n["shares"]]
assert j(c("calendar_notifications", {"dismiss": ids}))["dismissed"] == len(ids)
assert j(c("calendar_notifications", {})).get("nothing_new")

# Deleting an organized event cancels it for the participants.
asked.clear()
dl = j(c("delete_event", {"ids": [inv["event"]["id"]]}))
assert B in dl["cancellation_sent_to"] and "cancelled" in asked[-1], (dl, asked)
wait(lambda: all(e.get("status") == "cancelled" for e in bob_copy(f"Dinner {tag}")) or not bob_copy(f"Dinner {tag}"), "bob's copy cancelled")

# Stop sharing.
c("share_calendar", {"with": B, "access": "none"})
mine = next(x for x in j(c("list_calendars", {}))["calendars"] if x.get("default"))
assert "shared_with" not in mine, mine
print("sharing_test: ok")
