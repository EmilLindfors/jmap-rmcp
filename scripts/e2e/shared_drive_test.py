#!/usr/bin/env python3
"""A group's file storage: alice saves an email attachment into it through the MCP server, and bob, who
is in the group, opens the link with his own password. alice's own storage stays hers."""
import base64, json, sys, time, urllib.error, urllib.request
sys.path.insert(0, '.')
from mcp import Mcp, text
import jm

B = "bob@example.test"
GROUP = "household@example.test"
m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef")
m.init({"elicitation": {"form": {}}})


def c(name, args, ok=True):
    r = m.call(name, args, on_request=lambda _: {"action": "accept", "content": {"confirm": True}})
    print(f"== {name} {json.dumps(args)[:200]} error={r.get('isError')}\n{text(r)[:1200]}")
    if ok:
        assert not r.get("isError"), f"{name} failed"
    return r


def j(r):
    return json.loads(text(r))


def admin(calls):
    body = {"using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:stalwart:jmap"], "methodCalls": calls}
    return jm.raw(jm.BASE + "/jmap/", json.dumps(body).encode(), user=jm.cfg["admin_user"], pw=jm.cfg["admin_pass"])["methodResponses"]


def get(link, user, pw):
    r = urllib.request.Request(link.replace("https://mail.example.test", jm.BASE))
    r.add_header("Authorization", "Basic " + base64.b64encode(f"{user}:{pw}".encode()).decode())
    r.add_header("Host", "mail.example.test")
    try:
        with jm._opener.open(r, timeout=20) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as e:
        return e.code, b""


# A group alice and bob are in.
dom = admin([["x:Domain/query", {}, "d"]])[0][1]["ids"][0]
gid = admin([["x:Account/set", {"create": {"g": {"@type": "Group", "name": "household", "domainId": dom}}}, "g"]])[0][1]["created"]["g"]["id"]
ids = {jm.account(): None, jm.account(B): None}
r = admin([["x:Account/set", {"update": {i: {"memberGroupIds": {gid: True}} for i in ids}}, "u"]])
assert len(r[0][1].get("updated") or {}) == 2, r
for _ in range(40):
    if any(a["name"] == GROUP for a in jm.session()["accounts"].values()):
        break
    time.sleep(0.5)

acct, tag = jm.account(), str(time.time_ns())[-6:]
inbox = next(b["id"] for b in jm.mailboxes() if b["role"] == "inbox")


def ticket_email(subject, content):
    """Puts an email with ticket.pdf in alice's inbox; returns its id and the attachment's."""
    msg = (f"From: <train@example.org>\r\nTo: {jm.USER}\r\nSubject: {subject}\r\nMessage-ID: <{time.time_ns()}@example.org>\r\n"
           "MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nYour ticket.\r\n"
           "--b\r\nContent-Type: application/pdf; name=\"ticket.pdf\"\r\nContent-Disposition: attachment; filename=\"ticket.pdf\"\r\n"
           "Content-Transfer-Encoding: base64\r\n\r\n" + base64.b64encode(content).decode() + "\r\n--b--\r\n")
    up = jm.raw(f"{jm.BASE}/jmap/upload/{acct}/", msg.encode(), "message/rfc822")
    eid = jm.jmap([["Email/import", {"accountId": acct, "emails": {"0": {"blobId": up["blobId"], "mailboxIds": {inbox: True}}}}, "i"]])[0][1]["created"]["0"]["id"]
    return {"email_id": eid, "attachment_id": j(c("get_email", {"id": eid}))["attachments"][0]["id"]}


# The name needs encoding in a link.
content = f"Ticket {tag}, Hallsberg to Enköping.".encode()
first = ticket_email(f"Ticket {tag}", content)
assert GROUP in j(c("list_files", {})).get("shared_storages", [])
folder, name = f"Tickets {tag}", "Enköping 23 dec.pdf"
args = {**first, "folder": folder, "name": name}
s = j(c("save_attachment_to_drive", {**args, "storage": GROUP}))
assert s["saved"] == f"{folder}/{name}" and s["storage"] == GROUP, s
again = j(c("save_attachment_to_drive", {**args, "storage": GROUP.upper()}))
assert again.get("already_saved") and again["link"] == s["link"], again

# bob opens the link; a wrong password does not.
assert get(s["link"], B, jm.PW) == (200, content), s["link"]
assert get(s["link"], B, "wrong")[0] == 401

# It is in the group's storage only, and what alice keeps for herself is closed to bob.
assert [i["name"] for i in j(c("list_files", {"path": folder, "storage": GROUP}))["items"]] == [name]
assert c("list_files", {"path": folder}, ok=False).get("isError")
own = j(c("save_attachment_to_drive", args))
assert own["storage"] == jm.USER and own["link"] != s["link"], own
assert get(own["link"], jm.USER, jm.PW) == (200, content)
assert get(own["link"], B, jm.PW)[0] in (403, 404)

# A corrected ticket takes the first one's name, and the link people already have opens it.
changed = f"Ticket {tag}, Hallsberg to Enköping, seat 4.".encode()
old = "Enköping 23 dec (replaced).pdf"
c("move_file", {"path": f"{folder}/{name}", "new_name": old, "storage": GROUP})
s2 = j(c("save_attachment_to_drive", {**args, **ticket_email(f"Changed ticket {tag}", changed), "storage": GROUP}))
assert s2["link"] == s["link"] and get(s["link"], B, jm.PW) == (200, changed), s2
assert {i["name"] for i in j(c("list_files", {"path": folder, "storage": GROUP}))["items"]} == {name, old}

# A storage nobody shares is refused by name, and the ones there are get named.
r = c("save_attachment_to_drive", {**args, "storage": "carol@example.test"}, ok=False)
assert r.get("isError") and "unknown storage" in text(r) and GROUP in text(r), text(r)
# bob shares no files. Once he shares a calendar, as sharing_test has him do, his account is in
# alice's session and can be named, but the server still refuses.
assert c("save_attachment_to_drive", {**args, "storage": B}, ok=False).get("isError")
assert not [n for n in jm.jmap([["FileNode/get", {"accountId": jm.account(B)}, "0"]], B)[0][1]["list"] if tag in n["name"]]
print("shared_drive_test: ok")
