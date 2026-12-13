#!/usr/bin/env python3
"""Every tool over Streamable HTTP (2025-06-18, classic elicitation) against the static-mode server."""
import json, sys
sys.path.insert(0, '.')
from mcp import Mcp, text
m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef")
m.init({"elicitation": {"form": {}}})
asked = []
def accept(req):
    asked.append(req["params"].get("message"))
    print("  ELICIT:", json.dumps(req["params"])[:600])
    props = req["params"]["requestedSchema"]["properties"]
    content = {}
    for k, v in props.items():
        if v.get("type") == "boolean": content[k] = True
        elif "enum" in v: content[k] = v["enum"][0]
        elif "oneOf" in v: content[k] = v["oneOf"][0]["const"]
        else: content[k] = "x"
    return {"action": "accept", "content": content}
def c(name, args, **kw):
    r = m.call(name, args, on_request=accept, **kw)
    print(f"== {name} {json.dumps(args)[:200]} error={r.get('isError')}\n{text(r)[:1200]}")
    assert not r.get("isError"), f"{name} failed"
    return r
emails = json.loads(text(m.call("search_emails", {})))["emails"]
lunch = next(e for e in emails if "Lunch" in e["subject"])
c("get_email", {"id": lunch["id"]})
c("get_thread", {"thread_id": lunch["thread"]})
full = json.loads(text(m.call("get_email", {"id": lunch["id"]})))
att = full["attachments"][0]
c("get_attachment", {"email_id": lunch["id"], "attachment_id": att["id"]})
c("update_emails", {"ids": [lunch["id"]], "read": True, "flagged": True})
c("create_folder", {"name": "Projects/2026"})
c("move_emails", {"ids": [lunch["id"]], "mailbox": "Projects/2026"})
c("list_mailboxes", {})
c("create_draft", {"to": ["dave@example.org"], "subject": "Re: Lunch", "body": "Friday works.", "reply_to_email_id": lunch["id"]})
c("send_email", {"to": ["bob@example.test"], "subject": "Hello Bob", "body": "Test message from the MCP server."})
c("vacation_response", {"enabled": True, "subject": "Away", "text_body": "Back Monday."})
c("sieve_scripts", {"action": "put", "name": "test", "content": "require \"fileinto\";\nif header :contains \"subject\" \"report\" { fileinto \"Projects\"; }\n"})
c("sieve_scripts", {"action": "list"})
c("delete_emails", {"ids": [lunch["id"]], "permanent": True})
c("search_emails", {})
