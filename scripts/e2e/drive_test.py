#!/usr/bin/env python3
"""File storage (JMAP FileNode): save an email attachment into a new folder, find and read it, never
overwrite a file of the same name, move, rename and delete (confirmed)."""
import json, sys, time
sys.path.insert(0, '.')
from mcp import Mcp, text
import jm

m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef")
m.init({"elicitation": {"form": {}}})
asked = []


def accept(req):
    asked.append(req["params"].get("message", ""))
    return {"action": "accept", "content": {"confirm": True}}


def c(name, args, ok=True):
    r = m.call(name, args, on_request=accept)
    print(f"== {name} {json.dumps(args)[:200]} error={r.get('isError')}\n{text(r)[:1200]}")
    if ok:
        assert not r.get("isError"), f"{name} failed"
    return r


def j(r):
    return json.loads(text(r))


names = {t["name"] for t in m.request("tools/list")["tools"]}
assert {"list_files", "search_files", "get_file", "save_attachment_to_drive", "create_drive_folder", "move_file", "delete_file"} <= names, names

tag = str(time.time_ns())[-6:]
# An email with a text "warranty" attachment.
acct = jm.account()
msg = (f"From: <shop@example.org>\r\nTo: {jm.USER}\r\nSubject: Warranty {tag}\r\nMessage-ID: <w{tag}@example.org>\r\n"
       "MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nYour receipt.\r\n"
       "--b\r\nContent-Type: text/plain; name=\"tv warranty.txt\"\r\nContent-Disposition: attachment; filename=\"tv warranty.txt\"\r\n\r\n"
       f"TV warranty valid until 2029-05-01. Serial {tag}.\r\n--b--\r\n")
up = jm.raw(f"{jm.BASE}/jmap/upload/{acct}/", msg.encode(), "message/rfc822")
inbox = next(b["id"] for b in jm.mailboxes() if b["role"] == "inbox")
eid = jm.jmap([["Email/import", {"accountId": acct, "emails": {"0": {"blobId": up["blobId"], "mailboxIds": {inbox: True}}}}, "i"]])[0][1]["created"]["0"]["id"]
att = j(c("get_email", {"id": eid}))["attachments"][0]

folder = f"Documents{tag}/Receipts/2026"
s = j(c("save_attachment_to_drive", {"email_id": eid, "attachment_id": att["id"], "folder": folder}))
assert s["saved"] == f"{folder}/tv warranty.txt", s
assert s["created_folders"] == [f"Documents{tag}", f"Documents{tag}/Receipts", folder], s
# Saving it again: recognized, not duplicated.
again = j(c("save_attachment_to_drive", {"email_id": eid, "attachment_id": att["id"], "folder": folder}))
assert again.get("already_saved") and again["id"] == s["id"], again
# Another file of that name is never overwritten...
c("save_attachment_to_drive", {"email_id": eid, "attachment_id": att["id"], "folder": folder, "name": "other.txt"})
up2 = jm.raw(f"{jm.BASE}/jmap/upload/{acct}/", b"something else entirely", "text/plain")
listing = j(c("list_files", {"path": folder}))
assert [i["name"] for i in listing["items"]] == ["other.txt", "tv warranty.txt"], listing
clash_folder = j(c("create_drive_folder", {"path": f"Documents{tag}/Clash"}))
assert clash_folder["created"] == [f"Documents{tag}/Clash"], clash_folder
assert j(c("create_drive_folder", {"path": f"Documents{tag}/Clash"}))["existed"]
jm.jmap([["FileNode/set", {"accountId": acct, "create": {"x": {"@type": "File", "name": "tv warranty.txt", "parentId": clash_folder["id"], "blobId": up2["blobId"]}}}, "0"]])
r = c("save_attachment_to_drive", {"email_id": eid, "attachment_id": att["id"], "folder": f"Documents{tag}/Clash"}, ok=False)
assert r.get("isError") and "already exists" in text(r), text(r)
# ...unless asked to save under a new name.
ren = j(c("save_attachment_to_drive", {"email_id": eid, "attachment_id": att["id"], "folder": f"Documents{tag}/Clash", "on_conflict": "rename"}))
assert ren["saved"] == f"Documents{tag}/Clash/tv warranty (2).txt", ren

# Find and read it.
found = j(c("search_files", {"name": "warranty", "folder": f"Documents{tag}/Receipts"}))["files"]
assert [f["path"] for f in found] == [f"{folder}/tv warranty.txt"], found
for _ in range(30):  # contents are indexed in the background
    found = j(c("search_files", {"text": tag}))["files"]
    if found:
        break
    time.sleep(0.5)
assert any(f["id"] == s["id"] for f in found), found
content = j(c("get_file", {"path": f"{folder}/tv warranty.txt"}))
assert "2029-05-01" in content["content"], content
assert c("get_file", {"path": folder}, ok=False).get("isError")
assert "does not exist" in text(c("list_files", {"path": f"Documents{tag}/Nope"}, ok=False))

# Move and rename.
mv = j(c("move_file", {"path": f"{folder}/other.txt", "to_folder": f"Documents{tag}", "new_name": "receipt.txt"}))
assert mv["path"] == f"Documents{tag}/receipt.txt", mv
assert c("move_file", {"path": f"Documents{tag}", "to_folder": folder}, ok=False).get("isError")
assert c("move_file", {"path": f"Documents{tag}/receipt.txt", "new_name": "a/b"}, ok=False).get("isError")

# Delete: a non-empty folder only with recursive, always confirmed.
asked.clear()
r = c("delete_file", {"path": f"Documents{tag}/Receipts"}, ok=False)
assert r.get("isError") and "recursive" in text(r) and not asked
c("delete_file", {"path": f"Documents{tag}/receipt.txt"})
assert asked and "receipt.txt" in asked[-1]
d = j(c("delete_file", {"path": f"Documents{tag}/Receipts", "recursive": True}))
assert d["items_inside"] == 2, d
assert [i["name"] for i in j(c("list_files", {"path": f"Documents{tag}"}))["items"]] == ["Clash"]
print("drive_test: ok")
gone = jm.jmap([["FileNode/get", {"accountId": acct, "ids": [s["id"]]}, "0"]])[0][1]
assert gone["notFound"] == [s["id"]], gone
print("drive_test: no orphans")
