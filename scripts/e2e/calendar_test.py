#!/usr/bin/env python3
"""Calendar and contacts against the static-mode server: an airline booking email (with schedule
change and cancellation), an inline invitation, a vCard, a whole address book, and birthdays."""
import base64, json, ssl, sys, urllib.request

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
    body = {"using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:ietf:params:jmap:contacts"], "methodCalls": calls}
    return raw(BASE + "/jmap/", json.dumps(body).encode())["methodResponses"]


acct = raw(BASE + "/jmap/session")["primaryAccounts"]["urn:ietf:params:jmap:mail"]
inbox = next(m["id"] for m in jmap([["Mailbox/get", {"accountId": acct}, "m"]])[0][1]["list"] if m["role"] == "inbox")


def seed(msg):
    up = raw(f"{BASE}/jmap/upload/{acct}/", msg.replace("\n", "\r\n").encode(), "message/rfc822")
    r = jmap([["Email/import", {"accountId": acct, "emails": {"0": {"blobId": up["blobId"], "mailboxIds": {inbox: True}}}}, "i"]])
    return r[0][1]["created"]["0"]["id"]


def ics(method, events):
    return "BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//Example Air//Booking//EN\nMETHOD:%s\n%sEND:VCALENDAR\n" % (method, "".join(events))


def vevent(uid, seq, start, end, tz_start, tz_end, summary, location, status="CONFIRMED"):
    return (f"BEGIN:VEVENT\nUID:{uid}\nSEQUENCE:{seq}\nDTSTAMP:20261201T120000Z\nDTSTART;TZID={tz_start}:{start}\n"
            f"DTEND;TZID={tz_end}:{end}\nSUMMARY:{summary}\nLOCATION:{location}\nSTATUS:{status}\n"
            f"DESCRIPTION:Booking reference ZX9K2L. Seat 14C.\n"
            f"ORGANIZER;CN=Example Air:mailto:noreply@air.example\n"
            f"ATTENDEE;CN=Alice;PARTSTAT=ACCEPTED:mailto:alice@example.test\nEND:VEVENT\n")


def booking_email(subject, cal, msgid):
    return f"""From: Example Air <noreply@air.example>
To: alice@example.test
Subject: {subject}
Date: Sun, 13 Dec 2026 10:00:00 +0000
Message-ID: <{msgid}@air.example>
MIME-Version: 1.0
Content-Type: multipart/mixed; boundary="mix"

--mix
Content-Type: text/html; charset=utf-8

<p>Thank you for flying with Example Air. Your itinerary is attached.</p>
--mix
Content-Type: text/calendar; charset=utf-8; method=PUBLISH; name="itinerary.ics"
Content-Disposition: attachment; filename="itinerary.ics"

{cal}
--mix--
"""


out_v = lambda seq, start, end: vevent("ZX9K2L-1@air.example", seq, start, end, "Europe/Oslo", "Europe/London",
                                       "Flight EA123 Oslo - London", "Oslo Airport (OSL)")
ret_v = lambda seq, status="CONFIRMED": vevent("ZX9K2L-2@air.example", seq, "20261228T180000", "20261228T212000",
                                               "Europe/London", "Europe/Oslo", "Flight EA124 London - Oslo",
                                               "London Heathrow (LHR)", status)
booking = seed(booking_email("Your booking ZX9K2L", ics("PUBLISH", [out_v(0, "20261222T101500", "20261222T115500"), ret_v(0)]), "b1"))
change = seed(booking_email("Schedule change ZX9K2L", ics("PUBLISH", [out_v(1, "20261222T123000", "20261222T141000")]), "b2"))
cancel = seed(booking_email("Cancellation ZX9K2L", ics("CANCEL", [ret_v(1, "CANCELLED")]), "b3"))
invite = seed("""From: Bob <bob@example.test>
To: alice@example.test
Subject: Planning meeting
Date: Sun, 13 Dec 2026 11:00:00 +0000
MIME-Version: 1.0
Content-Type: multipart/alternative; boundary="alt"

--alt
Content-Type: text/plain; charset=utf-8

Let's plan the trip.
--alt
Content-Type: text/calendar; charset=utf-8; method=REQUEST

""" + ics("REQUEST", ["BEGIN:VEVENT\nUID:plan-1@example.test\nDTSTAMP:20261201T120000Z\nDTSTART:20261215T090000Z\nDURATION:PT30M\n"
                      "SUMMARY:Trip planning\nORGANIZER:mailto:bob@example.test\nATTENDEE;RSVP=TRUE:mailto:alice@example.test\nEND:VEVENT\n"]) + """
--alt--
""")
vcard = seed("""From: Frank <frank@example.org>
To: alice@example.test
Subject: My new contact details
Date: Sun, 13 Dec 2026 12:00:00 +0000
MIME-Version: 1.0
Content-Type: multipart/mixed; boundary="mix"

--mix
Content-Type: text/plain; charset=utf-8

Here is my card. My birthday is on 9 March, by the way.
--mix
Content-Type: text/vcard; name="frank.vcf"
Content-Disposition: attachment; filename="frank.vcf"

BEGIN:VCARD
VERSION:4.0
FN:Frank Example
N:Example;Frank;;;
EMAIL;TYPE=work:frank@example.org
TEL;TYPE=cell:+47 911 22 333
ORG:Example Logistics
END:VCARD
--mix--
""")
PEOPLE = 400


def phone_card(i, name="Person"):
    """A contact as an iPhone exports it: no UID, and one in three has no email address."""
    lines = ["BEGIN:VCARD", "VERSION:3.0", "PRODID:-//Apple Inc.//iPhone OS 26.6//EN", f"N:{name}{i:03d};Test;;;",
             f"FN:Test {name}{i:03d}", f"TEL;type=CELL;type=VOICE;type=pref:+47 900 {i // 1000:02d} {i % 1000:03d}"]
    if i % 3:
        lines += [f"item1.EMAIL;type=INTERNET;type=pref:person{i:03d}@example.org", "item1.X-ABLabel:_$!<Home>!$_"]
    return "\n".join(lines + ["END:VCARD"])


# Everybody once, one of them twice under another name, and Frank, whose card came by itself.
people = [phone_card(i) for i in range(PEOPLE)] + [phone_card(1, "Double"), """BEGIN:VCARD
VERSION:3.0
FN:Frank from work
EMAIL:frank@example.org
END:VCARD"""]
address_book = seed("""From: Alice <alice@example.test>
To: alice@example.test
Subject: My contacts
Date: Sun, 13 Dec 2026 12:30:00 +0000
MIME-Version: 1.0
Content-Type: multipart/mixed; boundary="mix"

--mix
Content-Type: text/plain; charset=utf-8

Everybody.
--mix
Content-Type: text/vcard; name="Contacts.vcf"
Content-Disposition: attachment; filename="Contacts.vcf"

""" + "\n".join(people) + """
--mix--
""")
plain = seed("""From: Example Rail <tickets@rail.example>
To: alice@example.test
Subject: Your train ticket
Date: Sun, 13 Dec 2026 13:00:00 +0000
Content-Type: text/plain; charset=utf-8

Train R10 from Oslo S to Oslo Airport, 22 December 2026, departs 08:42, arrives 09:05.
""")

m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef")
m.init()
names = [t["name"] for t in m.request("tools/list")["tools"]]
for t in ["list_calendars", "search_events", "create_event", "import_from_email", "search_contacts", "update_contact"]:
    assert t in names, t


def c(name, args, ok=True):
    r = m.call(name, args)
    print(f"== {name} {json.dumps(args)[:160]} error={r.get('isError')}\n{text(r)[:900]}")
    assert bool(r.get("isError")) != ok, f"{name}: unexpected result"
    return json.loads(text(r)) if ok else text(r)


# 1. The booking: two flights, private copies (no participants), local times and zones kept.
r = c("import_from_email", {"email_id": booking, "reminders_minutes": [180]})
assert [x["action"] for x in r["results"]] == ["created", "created"], r
out = next(x["event"] for x in r["results"] if "EA123" in x["event"]["title"])
assert (out["start"], out["time_zone"], out["end"], out["end_time_zone"]) == ("2026-12-22T10:15", "Europe/Oslo", "2026-12-22T11:55", "Europe/London"), out
assert out["reminders_minutes"] == [180]
ev = c("get_event", {"id": out["id"]})
assert "participants" not in ev, "participants must be dropped"
# Importing the same email again changes nothing.
r = c("import_from_email", {"email_id": booking})
assert [x["action"] for x in r["results"]] == ["unchanged", "unchanged"], r

# 2. Schedule change: same UID, higher sequence; the user's reminder is kept.
r = c("import_from_email", {"email_id": change})
x = r["results"][0]
assert x["action"] == "updated" and x["event"]["id"] == out["id"] and x["event"]["start"] == "2026-12-22T12:30", x
assert x["event"]["reminders_minutes"] == [180]
# The older booking cannot undo it.
r = c("import_from_email", {"email_id": booking})
assert r["results"][0]["action"] == "unchanged" and "newer" in r["results"][0].get("reason", ""), r

# 3. Cancellation of the return flight: kept, marked cancelled.
r = c("import_from_email", {"email_id": cancel})
assert r["results"][0]["action"] == "cancelled" and r["results"][0]["event"]["status"] == "cancelled", r

# 4. Inline invitation (multipart/alternative): imported as a private event.
r = c("import_from_email", {"email_id": invite})
assert r["results"][0]["action"] == "created" and r["results"][0]["event"]["start_utc"] == "2026-12-15T09:00:00Z", r

# 5. No attachment: the tool says what to do instead; the agent creates the event from the text.
msg = c("import_from_email", {"email_id": plain}, ok=False)
assert "create_event" in msg
r = c("create_event", {"title": "Train R10 Oslo S → Oslo Airport", "start": "2026-12-22T08:42", "end": "2026-12-22T09:05",
                       "time_zone": "Europe/Oslo", "location": "Oslo S", "end_location": "Oslo Airport"})
assert r["created"] and r["event"]["duration"] == "PT23M"
r = c("search_events", {"after": "2026-12-22", "before": "2026-12-23", "time_zone": "Europe/Oslo"})
assert [e["title"] for e in r["events"]] == ["Train R10 Oslo S → Oslo Airport", "Flight EA123 Oslo - London"], r

# 6. vCard: contact created; a second import finds it; the birthday from the text is added.
r = c("import_from_email", {"email_id": vcard})
x = r["results"][0]
assert x["action"] == "created" and x["contact"]["name"] == "Frank Example", x
assert c("import_from_email", {"email_id": vcard})["results"][0]["action"] == "exists"
fid = x["contact"]["id"]
r = c("update_contact", {"id": fid, "birthday": "--03-09", "add_birthday_event": True})
assert r["contact"]["birthday"] == "--03-09" and r["birthday_event"]["created"], r
assert not c("update_contact", {"id": fid, "add_birthday_event": True})["birthday_event"]["created"]
r = c("search_contacts", {"email": "frank@example.org"})
assert r["contacts"][0]["phones"][0]["label"] == "mobile"

# 7. A whole address book: a call for each contact would meet the server's rate limit.
contacts = lambda: jmap([["ContactCard/query", {"accountId": acct, "limit": 1000, "calculateTotal": True}, "q"]])[0][1]
before = contacts()["total"]
r = c("import_from_email", {"email_id": address_book})
assert [(x["action"], x["count"]) for x in r["results"]] == [("created", PEOPLE), ("exists", 2)], r
assert r["results"][1]["names"] == ["Test Person001", "Frank Example"], r["results"][1]
assert contacts()["total"] == before + PEOPLE
# The same file again adds nobody, also not those without an address.
r = c("import_from_email", {"email_id": address_book})
assert [(x["action"], x["count"]) for x in r["results"]] == [("exists", PEOPLE + 2)], r
assert contacts()["total"] == before + PEOPLE
gone = [i for i in contacts()["ids"] if i != fid]
jmap([["ContactCard/set", {"accountId": acct, "destroy": gone}, "s"]])

# 8. A contact from scratch with birthday, no duplicates by email.
r = c("create_contact", {"given_name": "Grace", "surname": "Hopper", "emails": [{"address": "grace@example.org", "label": "work"}],
                         "birthday": "1906-12-09", "add_birthday_event": True})
assert r["created"] and r["birthday_event"]["created"], r
assert not c("create_contact", {"full_name": "G. Hopper", "emails": [{"address": "GRACE@example.org"}]})["created"]

# 9. Deleting needs confirmation.
c("delete_event", {"ids": [out["id"]]}, ok=False)
assert c("delete_event", {"ids": [out["id"]], "confirm": True})["destroyed"] == 1
print("calendar_test: ok")
