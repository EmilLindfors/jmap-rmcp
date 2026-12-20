#!/usr/bin/env python3
"""Servers agent_test.py needs besides Stalwart, all on one HTTPS port and told apart by host name:

- id.example.test: the OpenID Connect issuer of the agents. Only its keys are served; tokens are
  signed here with the openssl command.
- mail.rot.test: ben's mail server. Its access tokens last a second as the bridge sees it, and each
  refresh token works once. Mail comes from bob's mailbox on Stalwart.
- mail.evil.test: a mail server anyone could run, which says its user is alice@example.test.
"""
import base64, http.server, json, secrets, ssl, subprocess, threading, time, urllib.error, urllib.parse, urllib.request

import jm

PORT = 9443
ISSUER = "https://id.example.test"
AUDIENCE = "http://127.0.0.1:8094/mcp"
AGENT = "agent-sub-1"


def b64(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def openssl(*a, data=None):
    return subprocess.run(["openssl", *a], input=data, check=True, capture_output=True).stdout


for name in ("good", "wrong"):
    openssl("genrsa", "-out", f"{name}.pem", "2048")
openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "tls.key", "-out", "tls.crt", "-days", "2", "-subj", "/CN=fakes")


def jwks():
    n = openssl("rsa", "-in", "good.pem", "-noout", "-modulus").decode().strip().split("=")[1]
    return {"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256", "e": "AQAB", "n": b64(bytes.fromhex(n))}]}


def token(key="good", typ="at+jwt", **claims):
    """An access token of the agent; a claim given as None is left out."""
    now = int(time.time())
    c = {"iss": ISSUER, "aud": AUDIENCE, "sub": AGENT, "iat": now, "exp": now + 900, **claims}
    parts = [{"alg": "RS256", "typ": typ, "kid": "k1"}, {k: v for k, v in c.items() if v is not None}]
    body = ".".join(b64(json.dumps(p).encode()) for p in parts)
    return body + "." + b64(openssl("dgst", "-sha256", "-sign", f"{key}.pem", data=body.encode()))


class Mail:
    """A mail server with one user, whose sign-in page always agrees."""

    def __init__(self, host, username):
        self.base, self.username = f"https://{host}", username
        self.codes, self.access, self.refresh = {}, {}, None
        self.refreshes, self.api_calls, self.lock = 0, 0, threading.Lock()

    def meta(self):
        return {"issuer": self.base, "authorization_endpoint": self.base + "/login", "token_endpoint": self.base + "/token",
                "registration_endpoint": self.base + "/register", "code_challenge_methods_supported": ["S256"],
                "scopes_supported": ["urn:ietf:params:oauth:scope:mail"], "token_endpoint_auth_methods_supported": ["none"]}

    def sign_in(self, location):
        """What the person's browser does on the sign-in page; returns the callback's query."""
        q = dict(urllib.parse.parse_qsl(urllib.parse.urlparse(location).query))
        code = secrets.token_urlsafe(16)
        self.codes[code] = q["code_challenge"]
        return urllib.parse.urlencode({"code": code, "state": q["state"]})

    def issue(self, f):
        with self.lock:
            if f["grant_type"] == "authorization_code":
                import hashlib
                if self.codes.pop(f["code"], None) != b64(hashlib.sha256(f["code_verifier"].encode()).digest()):
                    return 400, {"error": "invalid_grant"}
            elif f.get("refresh_token") != self.refresh or not self.refresh:
                return 400, {"error": "invalid_grant"}
            else:
                self.refreshes += 1
            # The bridge refreshes 30 seconds before the end.
            access, self.refresh = secrets.token_urlsafe(16), secrets.token_urlsafe(16)
            self.access[access] = time.time() + 31
            return 200, {"access_token": access, "token_type": "Bearer", "refresh_token": self.refresh, "expires_in": 31}

    def authorized(self, header):
        return self.access.get((header or "").removeprefix("Bearer "), 0) > time.time()


MAIL = {m.base.removeprefix("https://"): m for m in
        (Mail("mail.rot.test", "ben@rot.test"), Mail("mail.evil.test", "alice@example.test"))}
ROT, EVIL = MAIL["mail.rot.test"], MAIL["mail.evil.test"]
# The host names people's addresses lead to.
HOSTS = {**MAIL, "rot.test": ROT, "evil.test": EVIL}


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, status, body, ctype="application/json", headers=()):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        for k, v in (("Content-Type", ctype), ("Content-Length", str(len(data))), *headers):
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        host, path = self.headers["Host"].split(":")[0], urllib.parse.urlparse(self.path).path
        if host == "id.example.test":
            docs = {"/.well-known/openid-configuration": {"issuer": ISSUER, "jwks_uri": ISSUER + "/keys"}, "/keys": jwks()}
            return self.reply(200, docs[path]) if path in docs else self.reply(404, {})
        m = HOSTS[host]
        if path == "/.well-known/jmap":
            return self.reply(302, {}, headers=[("Location", m.base + "/jmap/session")])
        if path == "/.well-known/oauth-authorization-server":
            return self.reply(200, m.meta())
        if path.startswith("/jmap/"):
            return self.jmap(m)
        self.reply(404, {})

    def do_POST(self):
        m = HOSTS[self.headers["Host"].split(":")[0]]
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.path == "/register":
            return self.reply(201, {"client_id": "bridge"})
        if self.path == "/token":
            return self.reply(*m.issue(dict(urllib.parse.parse_qsl(body.decode()))))
        self.jmap(m, body)

    def jmap(self, m, body=None):
        """Passes a request on to bob's mailbox on Stalwart."""
        if not m.authorized(self.headers["Authorization"]):
            return self.reply(401, {})
        m.api_calls += 1
        r = urllib.request.Request(jm.BASE + self.path, data=body, method=self.command)
        r.add_header("Authorization", "Basic " + base64.b64encode(f"bob@example.test:{jm.PW}".encode()).decode())
        r.add_header("Host", "mail.example.test")
        r.add_header("Content-Type", self.headers.get("Content-Type") or "application/json")
        try:
            with jm._opener.open(r, timeout=30) as resp:
                status, data, ctype = resp.status, resp.read(), resp.headers.get("Content-Type")
        except urllib.error.HTTPError as e:
            status, data, ctype = e.code, e.read(), e.headers.get("Content-Type")
        if self.path.startswith("/jmap/session"):
            s = json.loads(data.replace(b"https://mail.example.test", m.base.encode()))
            s["username"] = m.username
            s.pop("eventSourceUrl", None)  # so the bridge asks every minute instead
            data = json.dumps(s).encode()
        self.reply(status, data, ctype or "application/json")


def start():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain("tls.crt", "tls.key")
    server.socket = ctx.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()
