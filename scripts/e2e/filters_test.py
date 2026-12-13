#!/usr/bin/env python3
"""suggest_filters: three emails from one sender moved to one folder make one suggestion; installing it
adds a Sieve rule, and the next email from that sender is filed by Stalwart on delivery."""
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
    print(f"== {name} {json.dumps(args)[:200]} error={r.get('isError')}\n{text(r)[:1500]}")
    if ok:
        assert not r.get("isError"), f"{name} failed"
    return r


def j(r):
    return json.loads(text(r))


tag = str(time.time_ns())[-6:]
shop, news, other = f"shop{tag}@example.org", f"news{tag}.example.org", f"other{tag}@example.org"
folder = f"Receipts{tag}"
c("create_folder", {"name": folder})
c("create_folder", {"name": f"Lists{tag}"})
c("create_folder", {"name": f"Old{tag}"})

ids = []
for i in range(3):
    ids.append(jm.import_email(shop, f"Receipt {tag} {i}"))
for i in range(2):
    nid = jm.import_email("bounce@example.net", f"News {tag} {i}", headers={"List-Id": f"Newsletter <{news}>"})
    c("move_emails", {"ids": [nid], "mailbox": f"Lists{tag}"})

# Two moves: not yet.
for i in range(2):
    c("move_emails", {"ids": [ids[i]], "mailbox": folder})
assert j(c("suggest_filters", {}))["suggestions"] == []
# Moving to the inbox is not filing.
c("move_emails", {"ids": [ids[2]], "mailbox": "inbox"})
assert j(c("suggest_filters", {}))["suggestions"] == []
c("move_emails", {"ids": [ids[2]], "mailbox": folder})
sug = j(c("suggest_filters", {}))["suggestions"]
assert len(sug) == 1, sug
s = sug[0]
assert s["emails_moved"] == 3 and shop in s["sieve"] and folder in s["description"], s

# whats_new mentions it.
wn = j(c("whats_new", {"checkpoint": f"filters{tag}"}))
assert any(x["id"] == s["id"] for x in wn.get("filter_suggestions", [])), wn

# Install, through the user's confirmation.
asked.clear()
inst = j(c("suggest_filters", {"action": "install", "id": s["id"]}))
assert asked and shop in asked[0] and "fileinto" in asked[0], asked
if "out-of-office" in asked[0]:  # tools_test turned the reply on: the result says it is off now
    assert "out-of-office" in inst.get("note", ""), inst
scripts = j(c("sieve_scripts", {"action": "list"}))["scripts"]
active = [x for x in scripts if x["active"]]
assert len(active) == 1 and active[0]["id"] == inst["script_id"], scripts
content = j(c("sieve_scripts", {"action": "get", "id": inst["script_id"]}))["content"]
assert f'address :is "from" "{shop}"' in content, content

# A fourth email is filed by Stalwart, without the agent.
jm.deliver(shop, f"Receipt {tag} 4")
target = next(b["id"] for b in jm.mailboxes() if b["name"] == folder)
e = jm.find_email(f"Receipt {tag} 4")
assert list(e["mailboxIds"]) == [target], e
assert j(c("suggest_filters", {}))["suggestions"] == []

# Declined suggestions never come back.
oids = []
for i in range(4):
    oids.append(jm.import_email(other, f"Other {tag} {i}"))
for i in range(3):
    c("move_emails", {"ids": [oids[i]], "mailbox": f"Old{tag}"})
sug = j(c("suggest_filters", {}))["suggestions"]
assert len(sug) == 1 and other in sug[0]["sieve"], sug
c("suggest_filters", {"action": "decline", "id": sug[0]["id"]})
c("move_emails", {"ids": [oids[3]], "mailbox": f"Old{tag}"})
assert j(c("suggest_filters", {}))["suggestions"] == []
assert c("suggest_filters", {"action": "install", "id": sug[0]["id"]}, ok=False).get("isError")

# The list moves (two) never reached the threshold.
assert all(news not in x.get("sieve", "") for x in j(c("suggest_filters", {}))["suggestions"])
print("filters_test: ok")
