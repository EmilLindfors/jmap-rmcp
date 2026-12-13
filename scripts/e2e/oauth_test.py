#!/usr/bin/env python3
"""OAuth bridge end to end against Stalwart."""
import base64, hashlib, http.client, json, re, secrets, ssl, sys, urllib.parse
sys.path.insert(0, '.')
from mcp import Mcp, text

BRIDGE = ("127.0.0.1", 8091)
cfg = json.load(open('stalwart.json'))
ctx = ssl.create_default_context(); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE


def bridge(method, path, body=None, headers=None):
    c = http.client.HTTPConnection(*BRIDGE)
    c.request(method, path, body=body, headers=headers or {})
    r = c.getresponse()
    return r.status, dict((k.lower(), v) for k, v in r.getheaders()), r.read().decode()


def stalwart(method, path, body=None):
    c = http.client.HTTPSConnection("127.0.0.1", 443, context=ctx)
    c.request(method, path, body=json.dumps(body) if body else None, headers={"Host": "mail.example.test", "Content-Type": "application/json"})
    r = c.getresponse()
    return r.status, r.read().decode()


redirect = "http://127.0.0.1:9999/cb"
st, _, body = bridge("POST", "/register", json.dumps({"redirect_uris": [redirect], "client_name": "Test Assistant", "token_endpoint_auth_method": "none"}), {"Content-Type": "application/json"})
print("register", st, body[:200])
client_id = json.loads(body)["client_id"]

verifier = secrets.token_urlsafe(48)
challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
q = urllib.parse.urlencode({"response_type": "code", "client_id": client_id, "redirect_uri": redirect, "state": "xyz",
                            "code_challenge": challenge, "code_challenge_method": "S256", "resource": "http://127.0.0.1:8091/mcp", "scope": "mail"})
st, _, body = bridge("GET", "/authorize?" + q)
req_id = re.search(r'name="request" value="([^"]+)"', body).group(1)
print("authorize", st, "request id ok")

form = urllib.parse.urlencode({"request": req_id, "action": "allow", "email": cfg["email"]})
st, h, body = bridge("POST", "/authorize", form, {"Content-Type": "application/x-www-form-urlencoded", "Origin": "http://127.0.0.1:8091"})
print("submit", st, h.get("location", body[:800])[:300])
cookie = h["set-cookie"].split(";")[0]
mail_auth = urllib.parse.urlparse(h["location"])
mq = dict(urllib.parse.parse_qsl(mail_auth.query))

# Play the user's browser on Stalwart's login page.
st, body = stalwart("POST", "/api/auth", {"type": "authCode", "accountName": cfg["email"], "accountSecret": cfg["password"],
    "query": mail_auth.query, "consent": True})
print("stalwart login", st, body[:300])
out = json.loads(body)
if out["type"] == "consentRequired":
    st, body = stalwart("POST", "/api/auth", {"type": "authConsent", "token": out["token"], "query": mail_auth.query, "consent": True})
    print("consent", st, body[:300]); out = json.loads(body)
loc = urllib.parse.urlparse(out["location"])
assert loc.path == "/callback", loc
cb = loc.query
st, h, body = bridge("GET", "/callback?" + cb, headers={"Cookie": cookie})
print("callback", st, h.get("location", body[:800]))
rq = dict(urllib.parse.parse_qsl(urllib.parse.urlparse(h["location"]).query))
assert rq["state"] == "xyz" and rq["iss"] == "http://127.0.0.1:8091", rq

tok = urllib.parse.urlencode({"grant_type": "authorization_code", "code": rq["code"], "redirect_uri": redirect, "client_id": client_id,
                              "code_verifier": verifier, "resource": "http://127.0.0.1:8091/mcp"})
st, _, body = bridge("POST", "/token", tok, {"Content-Type": "application/x-www-form-urlencoded"})
print("token", st, body[:120])
t = json.loads(body)

m = Mcp("http://127.0.0.1:8091/mcp", t["access_token"])
m.init()
print("list_accounts:", text(m.call("list_accounts")))
print("search:", text(m.call("search_emails", {"limit": 2}))[:300])
# a second instance sharing the database accepts the token
m2 = Mcp("http://127.0.0.1:8092/mcp", t["access_token"])
m2.init()
r = m2.call("list_accounts")
print("second instance:", text(r)[:200])
assert not r.get("isError") and "alice@example.test" in text(r), r

# the calendars and contacts scopes were granted too
r = m.call("list_calendars")
print("calendars:", text(r)[:200])
assert not r.get("isError"), r
r = m.call("list_address_books")
print("address books:", text(r)[:200])
assert not r.get("isError"), r
# and the files scope
r = m.call("create_drive_folder", {"path": "OAuth/Check"})
print("drive:", text(r)[:200])
assert not r.get("isError"), r
r = m.call("list_files", {"path": "OAuth"})
assert not r.get("isError") and "Check" in text(r), r

# refresh rotation and reuse detection (before the code replay, which revokes the family)
ref = urllib.parse.urlencode({"grant_type": "refresh_token", "refresh_token": t["refresh_token"], "client_id": client_id})
st, _, body = bridge("POST", "/token", ref, {"Content-Type": "application/x-www-form-urlencoded"})
print("refresh", st, body[:80])
st, _, body = bridge("POST", "/token", ref, {"Content-Type": "application/x-www-form-urlencoded"})
print("refresh reuse", st, body)
t2 = json.loads(bridge("POST", "/token", ref, {"Content-Type": "application/x-www-form-urlencoded"})[2])
try:
    m2 = Mcp("http://127.0.0.1:8091/mcp", t["access_token"]); m2.init(); print("OLD TOKEN STILL WORKS (bad)")
except RuntimeError as e:
    print("old access token after reuse:", str(e)[:80])

# code replay: fails and revokes what the code issued
st2, _, b2 = bridge("POST", "/token", tok, {"Content-Type": "application/x-www-form-urlencoded"})
print("code replay", st2, b2)
assert st2 == 400
