#!/usr/bin/env python3
"""Confirmation over MRTR (protocol 2026-07-28) against the static-mode server."""
import json, sys, urllib.request
sys.path.insert(0, '.')
from mcp import Mcp, text
m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef", version="2026-07-28")
META = {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "t3", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}}}
def req(method, params):
    m.n += 1
    params = dict(params); params["_meta"] = META
    msgs = list(m.post({"jsonrpc": "2.0", "id": m.n, "method": method, "params": params}))
    return msgs[-1]
r = req("tools/list", {})
print("tools:", [t["name"] for t in r["result"]["tools"]] if "result" in r else r)
args = {"to": ["bob@example.test"], "subject": "MRTR test", "body": "Sent via the 2026-07-28 flow."}
r = req("tools/call", {"name": "send_email", "arguments": args})
print(json.dumps(r)[:900])
res = r["result"]
assert res.get("resultType") == "input_required", res
answers = {}
for k, ir in res["inputRequests"].items():
    answers[k] = {"action": "accept", "content": {"confirm": True}}
r = req("tools/call", {"name": "send_email", "arguments": args, "inputResponses": answers, "requestState": res["requestState"]})
print(json.dumps(r)[:900])
# replay must not work for another tool
r2 = req("tools/call", {"name": "delete_emails", "arguments": {"ids": ["x"], "permanent": True}, "inputResponses": answers, "requestState": res["requestState"]})
print("replay:", json.dumps(r2)[:600])
assert r["result"].get("resultType") == "complete" and not r["result"].get("isError"), r
assert r2["result"].get("isError"), r2
