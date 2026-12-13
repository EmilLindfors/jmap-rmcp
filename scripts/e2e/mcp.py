#!/usr/bin/env python3
"""Minimal Streamable HTTP MCP client for exercising jmap-rmcp."""
import json, sys, urllib.request

opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class Mcp:
    def __init__(self, url, token, version="2025-06-18"):
        self.url, self.token, self.version, self.session, self.n = url, token, version, None, 0

    def post(self, msg):
        r = urllib.request.Request(self.url, data=json.dumps(msg).encode(), method="POST")
        r.add_header("Authorization", "Bearer " + self.token)
        r.add_header("Content-Type", "application/json")
        r.add_header("Accept", "application/json, text/event-stream")
        r.add_header("MCP-Protocol-Version", self.version)
        if self.version >= "2026-07-28" and "method" in msg:
            r.add_header("Mcp-Method", msg["method"])
            if msg["method"] == "tools/call":
                r.add_header("Mcp-Name", msg["params"]["name"])
        if self.session:
            r.add_header("Mcp-Session-Id", self.session)
        try:
            resp = opener.open(r, timeout=60)
        except urllib.error.HTTPError as e:
            raise RuntimeError(f"HTTP {e.code}: {e.read().decode()[:500]}")
        sid = resp.headers.get("Mcp-Session-Id")
        if sid:
            self.session = sid
        if resp.headers.get("Content-Type", "").startswith("text/event-stream"):
            return self.sse(resp)
        body = resp.read().decode()
        return [json.loads(body)] if body.strip() else []

    def sse(self, resp):
        data = []
        for raw in resp:
            line = raw.decode().rstrip("\r\n")
            if line.startswith("data:"):
                data.append(line[5:].lstrip())
            elif line == "" and data:
                payload = "\n".join(data).strip(); data = []
                if payload:
                    yield json.loads(payload)

    def request(self, method, params=None, on_request=None):
        self.n += 1
        msgs = self.post({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params or {}})
        for m in msgs:
            if "method" in m and "id" in m and on_request:  # server-to-client request (elicitation)
                result = on_request(m)
                list(self.post({"jsonrpc": "2.0", "id": m["id"], "result": result}))
            elif m.get("id") == self.n:
                if "error" in m:
                    raise RuntimeError(json.dumps(m["error"]))
                return m["result"]
        raise RuntimeError(f"no response: {msgs}")

    def notify(self, method, params=None):
        list(self.post({"jsonrpc": "2.0", "method": method, "params": params or {}}))

    def init(self, capabilities=None):
        r = self.request("initialize", {"protocolVersion": self.version, "capabilities": capabilities or {},
                                        "clientInfo": {"name": "test", "version": "0"}})
        self.notify("notifications/initialized")
        return r

    def call(self, name, args=None, **kw):
        return self.request("tools/call", {"name": name, "arguments": args or {}}, **kw)


def text(res):
    return "\n".join(c.get("text", f"<{c['type']}>") for c in res.get("content", []))
