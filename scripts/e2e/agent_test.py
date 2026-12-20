#!/usr/bin/env python3
"""An agent signs in as itself and works in the mailboxes of people who allowed it.

Starts two bridges of its own that share a PostgreSQL schema, with the servers in fakes.py: alice's
mailbox is on Stalwart, ben's on a mail server that rotates its tokens, and a third mail server
claims alice's address.
"""
import base64, hashlib, http.client, json, os, queue, re, secrets, ssl, subprocess, sys, threading, time
import urllib.error, urllib.parse, urllib.request
sys.path.insert(0, '.')
import fakes, jm
from fakes import AGENT, EVIL, ISSUER, ROT, token
from mcp import Mcp, opener, text

A, B = 8094, 8095
PUBLIC = f"http://127.0.0.1:{A}"
URL = {p: f"http://127.0.0.1:{p}/mcp" for p in (A, B)}
ALICE, BEN = "alice@example.test", "ben@rot.test"
HEADER = "Jmap-Mcp-Mailbox"
FORM = {"Content-Type": "application/x-www-form-urlencoded", "Origin": PUBLIC}
KEY = base64.b64encode(secrets.token_bytes(32)).decode()
ctx = ssl.create_default_context(); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
fakes.start()


# ----- the bridges -----

def start_bridges():
    resolve = ["mail.example.test=127.0.0.1", "example.test=127.0.0.1"]
    resolve += [f"{h}=127.0.0.1:{fakes.PORT}" for h in ("id.example.test", *fakes.HOSTS)]
    env = {**os.environ, "JMAP_MCP_MASTER_KEY": KEY, "JMAP_MCP_PUBLIC_URL": PUBLIC,
           "JMAP_MCP_DATABASE_URL": "postgres://mcp:mcppw@127.0.0.1:55432/mcp?sslmode=disable&options=-c%20search_path%3Dagents",
           "JMAP_MCP_AGENT_ISSUER": ISSUER, "JMAP_MCP_AGENT_AUDIENCE": fakes.AUDIENCE,
           "JMAP_MCP_AGENTS": f"Household helper={AGENT}, Other=agent-sub-2",
           "JMAP_MCP_AGENT_MAIL_ISSUERS": f"https://mail.example.test, {ROT.base}/"}
    out = []
    for p in (A, B):
        out.append(subprocess.Popen([os.environ["BIN"], "serve", "--listen", f"127.0.0.1:{p}", "--allow-private-networks",
                                     "--dev-insecure-tls", "--dev-resolve", ",".join(resolve)],
                                    env=env, stderr=open(f"agents{p}.log", "ab")))
    for p in (A, B):
        for _ in range(100):
            try:
                if opener.open(f"http://127.0.0.1:{p}/healthz", timeout=2).status == 200:
                    break
            except OSError:
                time.sleep(0.2)
        else:
            raise AssertionError(f"the bridge on {p} did not start")
    return out


def log():
    return re.sub(r"\x1b\[[0-9;]*m", "", "".join(open(f"agents{p}.log").read() for p in (A, B)))


# ----- people -----

class Browser:
    """One person's browser on the bridge."""

    def __init__(self):
        self.cookies = {}

    def open(self, method, path, body=None, headers=None):
        c = http.client.HTTPConnection("127.0.0.1", A)
        h = dict(headers or {})
        if self.cookies:
            h["Cookie"] = "; ".join(f"{k}={v}" for k, v in self.cookies.items())
        c.request(method, path, body=body, headers=h)
        r = c.getresponse()
        for k, v in r.getheaders():
            if k.lower() == "set-cookie":
                assert "HttpOnly" in v and "SameSite=Lax" in v, v
                name, value = v.split(";")[0].split("=", 1)
                self.cookies[name] = value
                if not value:
                    del self.cookies[name]
        return r.status, r.getheader("Location"), r.read().decode()

    def sign_in(self, page, email):
        """From the bridge's sign-in page through the mail server and back."""
        req = re.search(r'name="request" value="([^"]+)"', page).group(1)
        st, loc, body = self.open("POST", "/authorize", urllib.parse.urlencode({"request": req, "action": "allow", "email": email}), FORM)
        if st == 400:
            return st, loc, body
        assert st == 303, (st, body)
        server = next((m for m in (ROT, EVIL) if loc.startswith(m.base)), None)
        return self.open("GET", "/callback?" + (server.sign_in(loc) if server else stalwart_sign_in(loc, email)))

    def connect(self, email):
        """Connects a mailbox on /connect, with no MCP client; leaves the agents' page open."""
        st, _, page = self.open("GET", "/connect")
        assert st == 200 and "Household helper" not in page, page
        st, loc, body = self.sign_in(page, email)
        assert (st, loc) == (303, PUBLIC + "/connect"), (st, loc, body)
        st, _, page = self.open("GET", "/connect")
        assert st == 200 and "Household helper" in page and email in page, page
        return page

    def set_agents(self, *subjects):
        st, _, page = self.open("POST", "/connect", urllib.parse.urlencode([("action", "save"), *(("agent", s) for s in subjects)]), FORM)
        assert st == 200 and "Saved." in page, (st, page)
        return page


def stalwart_sign_in(location, email):
    query = urllib.parse.urlparse(location).query

    def auth(body):
        c = http.client.HTTPSConnection("127.0.0.1", 443, context=ctx)
        c.request("POST", "/api/auth", body=json.dumps(body), headers={"Host": "mail.example.test", "Content-Type": "application/json"})
        return json.loads(c.getresponse().read())
    out = auth({"type": "authCode", "accountName": email, "accountSecret": jm.PW, "query": query, "consent": True})
    if out["type"] == "consentRequired":
        out = auth({"type": "authConsent", "token": out["token"], "query": query, "consent": True})
    return urllib.parse.urlparse(out["location"]).query


def assistant(email):
    """Connects a mailbox for an MCP client, as before; returns its access token."""
    b, redirect = Browser(), "http://127.0.0.1:9999/cb"
    st, _, body = b.open("POST", "/register", json.dumps({"redirect_uris": [redirect], "token_endpoint_auth_method": "none"}), {"Content-Type": "application/json"})
    client, verifier = json.loads(body)["client_id"], secrets.token_urlsafe(48)
    q = {"response_type": "code", "client_id": client, "redirect_uri": redirect, "state": "s", "code_challenge_method": "S256",
         "code_challenge": fakes.b64(hashlib.sha256(verifier.encode()).digest())}
    st, loc, body = b.sign_in(b.open("GET", "/authorize?" + urllib.parse.urlencode(q))[2], email)
    code = dict(urllib.parse.parse_qsl(urllib.parse.urlparse(loc).query))["code"]
    st, _, body = b.open("POST", "/token", urllib.parse.urlencode(
        {"grant_type": "authorization_code", "code": code, "redirect_uri": redirect, "client_id": client, "code_verifier": verifier}), FORM)
    assert b.open("GET", "/connect")[2].count("Household helper") == 0, "an assistant's sign-in opened the agents' page"
    return json.loads(body)["access_token"]


# ----- the agent -----

class Agent(Mcp):
    """An MCP client that names a mailbox."""

    def __init__(self, port, mailbox, tok=None, version="2025-06-18"):
        super().__init__(URL[port], tok or token(), version)
        self.mailbox = mailbox

    def open(self, method="POST", msg=None, timeout=60):
        r = urllib.request.Request(self.url, data=json.dumps(msg).encode() if msg else None, method=method)
        for k, v in {"Authorization": "Bearer " + self.token, "Content-Type": "application/json", "MCP-Protocol-Version": self.version,
                     "Accept": "text/event-stream" if method == "GET" else "application/json, text/event-stream"}.items():
            r.add_header(k, v)
        if self.version >= "2026-07-28" and msg:
            r.add_header("Mcp-Method", msg["method"])
        if self.mailbox is not None:
            r.add_header(HEADER, self.mailbox)
        if self.session:
            r.add_header("Mcp-Session-Id", self.session)
        return opener.open(r, timeout=timeout)

    def post(self, msg):
        resp = self.open("POST", msg)
        self.session = resp.headers.get("Mcp-Session-Id") or self.session
        if resp.headers.get("Content-Type", "").startswith("text/event-stream"):
            return self.sse(resp)
        body = resp.read().decode()
        return [json.loads(body)] if body.strip() else []

    def stream(self, method="GET", msg=None):
        """A long-lived response, as a queue that ends with None."""
        resp, q = self.open(method, msg, timeout=300), queue.Queue()

        def run():
            try:
                for ev in self.sse(resp):
                    q.put(ev)
            except Exception as e:  # noqa: BLE001
                print("  stream:", repr(e))
            q.put(None)
        threading.Thread(target=run, daemon=True).start()
        return q


def answer(mailbox, tok=None, port=A):
    """Status, headers and body for an agent's first request."""
    try:
        a = Agent(port, mailbox, tok)
        a.init()
        return 200, None, None
    except urllib.error.HTTPError as e:
        return e.code, sorted((k.lower(), v) for k, v in e.headers.items() if k.lower() != "date"), e.read()


def ok(r):
    assert not r.get("isError"), text(r)
    return json.loads(text(r))


def subjects(port, mailbox, tok=None):
    a = Agent(port, mailbox, tok)
    a.init()
    accounts = [x["email"] for x in ok(a.call("list_accounts"))["accounts"]]
    assert accounts == [mailbox], accounts
    return {e.get("subject") for e in ok(a.call("search_emails", {"limit": 50}))["emails"]}


def allowed_mail():
    """The agent gets each person's mail alone, by changing only the header."""
    tok = token()
    for port in (A, B):
        a, b = subjects(port, ALICE, tok), subjects(port, BEN, tok)
        assert "For alice only" in a and "For ben only" not in a, a
        assert "For ben only" in b and "For alice only" not in b, b


def updated(q, uri, secs):
    """Whether a notification for uri comes within secs; None if the stream ends first."""
    end = time.time() + secs
    while time.time() < end:
        try:
            ev = q.get(timeout=max(0.05, end - time.time()))
        except queue.Empty:
            return False
        if ev is None:
            return None
        if ev.get("method") == "notifications/resources/updated" and ev["params"]["uri"] == uri:
            return True
    return False


jm.import_email("carol@example.org", "For alice only", user=ALICE)
jm.import_email("carol@example.org", "For ben only", user="bob@example.test")
bridges = start_bridges()
try:
    # Nobody connected yet.
    refused = answer(ALICE)
    assert refused[0] == 403, refused

    # alice connects on the page and allows the agent; ben only connected an assistant.
    alice, ben = Browser(), Browser()
    page = alice.connect(ALICE)
    assert "checked" not in page, "an agent was allowed without being asked for"
    assert answer(ALICE) == refused, "connecting allowed the agent"
    page = alice.set_agents(AGENT, "not-listed")
    assert page.count(" checked") == 1, page
    ben_assistant = assistant(BEN)
    assert answer(ALICE)[0] == 200
    print("connected on the page and allowed an agent")

    # The same answer whatever the reason.
    for who, what in [(None, "no header"), ("nobody@example.test", "unknown"), (BEN, "connected but not allowed"), ("", "empty")]:
        for port in (A, B):
            assert answer(who, port=port) == refused, what
    assert answer(ALICE, token(sub="agent-sub-2")) == refused, "an agent alice did not allow"
    print("refusals are identical:", refused[0], refused[2])

    # The page itself: no sign-in, no change; other sites cannot post to it.
    save = urllib.parse.urlencode({"action": "save", "agent": AGENT})
    assert Browser().open("POST", "/connect", save, FORM)[0] == 400
    assert alice.open("POST", "/connect", save, {**FORM, "Origin": "https://evil.test"})[0] == 403
    st, _, page = Browser().sign_in(Browser().open("GET", "/connect")[2], "mallory@evil.test")
    assert st == 400 and "cannot be used with the mail server" in page, (st, page)

    ben.connect(BEN)
    ben.set_agents(AGENT)
    allowed_mail()
    print("each person's mail alone")

    # Tokens that do not count.
    now = int(time.time())
    bad = {"signature": token("wrong"), "issuer": token(iss="https://other.example.test"), "audience": token(aud="https://other.example.test"),
           "no audience": token(aud=None), "expired": token(iat=now - 900, exp=now - 60), "no expiry": token(exp=None),
           "subject": token(sub="agent-sub-3"), "ID token": token(typ="JWT", nonce="n"),
           "altered": token()[:-8] + "AAAAAAAA"}
    for what, t in bad.items():
        st, _, body = answer(ALICE, t)
        assert st == 401, (what, st, body)
    print("refused tokens:", ", ".join(bad))

    # An assistant's token with the header still reaches its own mailbox.
    a = Agent(A, ALICE, ben_assistant)
    a.init()
    assert [x["email"] for x in ok(a.call("list_accounts"))["accounts"]] == [BEN]
    found = {e.get("subject") for e in ok(a.call("search_emails", {"limit": 50}))["emails"]}
    assert "For ben only" in found and "For alice only" not in found, found
    assert "unknown account" in text(a.call("search_emails", {"account": ALICE}))

    # The mail server that claims alice's address is connected, but never reached by the agent.
    mallory = Mcp(URL[A], assistant("mallory@evil.test"))
    mallory.init()
    assert ALICE in text(mallory.call("list_accounts")) and "For ben only" in text(mallory.call("search_emails", {"limit": 50}))
    calls = EVIL.api_calls
    allowed_mail()
    alice.set_agents()
    assert answer(ALICE) == refused and answer(ALICE, port=B) == refused, "withdrawn, or the other server's mailbox"
    assert EVIL.api_calls == calls, "the agent reached the server that claims the address"
    alice.set_agents(AGENT)
    print("the server claiming alice's address is never reached")

    # A session belongs to the mailbox that opened it.
    s = Agent(A, ALICE)
    s.init()
    s.mailbox = BEN
    for method, msg in [("POST", {"jsonrpc": "2.0", "id": 9, "method": "tools/list", "params": {}}), ("GET", None), ("DELETE", None)]:
        try:
            s.open(method, msg)
            raise AssertionError(f"{method} in alice's session, naming ben")
        except urllib.error.HTTPError as e:
            assert e.code == 404, (method, e.code)
    s.mailbox = ALICE
    ok(s.call("list_accounts"))
    print("a session refuses another mailbox")

    # Subscriptions, one in each way, on the instance where nobody withdraws.
    uri = "jmap-mcp://changes/agent-test?include=mail"
    meta = {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {}}
    legacy = Agent(B, ALICE)
    legacy.init()
    while True:  # handle what is waiting
        r = ok(legacy.call("whats_new", {"checkpoint": "agent-test"}))
        if not r.get("token"):
            break
        ok(legacy.call("mark_handled", {"checkpoint": "agent-test", "token": r["token"]}))
    streams = {"resources/subscribe": legacy.stream()}
    legacy.request("resources/subscribe", {"uri": uri})
    streams["subscriptions/listen"] = Agent(B, ALICE, version="2026-07-28").stream("POST", {
        "jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen",
        "params": {"notifications": {"resourceSubscriptions": [uri]}, "_meta": meta}})
    time.sleep(3)
    jm.deliver("carol@example.org", "Agent news", to=ALICE)
    for how, q in streams.items():
        assert updated(q, uri, 30), f"no notification ({how})"
    alice.set_agents()
    withdrawn = time.time()
    assert answer(ALICE) == refused and answer(ALICE, port=B) == refused
    try:
        legacy.call("list_accounts")
        raise AssertionError("an open session outlived the permission")
    except urllib.error.HTTPError as e:
        assert e.code == 403, e.code
    jm.deliver("carol@example.org", "After withdrawal", to=ALICE)
    for how, q in streams.items():
        assert updated(q, uri, 30) is None, f"notified, or still open ({how})"
    print(f"withdrawn: refused at once, both subscriptions ended within {time.time() - withdrawn:.0f}s and said nothing")

    # ben's mail server rotates its tokens; the bridges restart and nobody signs in again.
    alice.set_agents(AGENT)
    for _ in range(3):
        time.sleep(1.5)
        allowed_mail()
    rotated = ROT.refreshes
    assert rotated >= 3, rotated
    for b in bridges:
        b.terminate()
    for b in bridges:
        b.wait(20)
    bridges = start_bridges()
    time.sleep(1.5)
    allowed_mail()
    assert ROT.refreshes > rotated
    print(f"after a restart and {ROT.refreshes} refreshes the agent still works")

    # Both instances refresh at the same moment: one is refused and takes what the other stored.
    for _ in range(5):
        time.sleep(1.5)
        got = []
        threads = [threading.Thread(target=lambda p=p: got.append(answer(BEN, port=p)[0])) for p in (A, B)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        assert got == [200, 200], got

    # Once the mail server ends the sign-in, the permission ends with it: signing in an assistant
    # again does not bring it back.
    ROT.refresh = None
    time.sleep(1.5)
    assert answer(BEN) == refused, "the sign-in ended"
    assistant(BEN)
    assert answer(BEN) == refused, "the permission came back by itself"
    said = log()
    for line in ("no mailbox with this address allowed it", "no longer renews the sign-in", 'agent=Household helper mailbox=ben@rot.test'):
        assert line in said, line
    assert "eyJ" not in said, "a token was logged"

    # Closing the page signs out.
    alice.open("POST", "/connect", "action=close", FORM)
    assert "Household helper" not in alice.open("GET", "/connect")[2]
finally:
    for b in bridges:
        b.terminate()
print("agent_test ok")
