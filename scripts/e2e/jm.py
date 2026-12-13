#!/usr/bin/env python3
"""Direct JMAP and SMTP access to the test Stalwart, for setting up and checking e2e tests."""
import base64, json, smtplib, ssl, time, urllib.request

cfg = json.load(open('stalwart.json'))
BASE, USER, PW = "https://127.0.0.1", cfg["email"], cfg["password"]
_ctx = ssl.create_default_context(); _ctx.check_hostname = False; _ctx.verify_mode = ssl.CERT_NONE
_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=_ctx))
USING = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:ietf:params:jmap:sieve",
         "urn:ietf:params:jmap:vacationresponse", "urn:ietf:params:jmap:filenode",
         "urn:ietf:params:jmap:calendars", "urn:ietf:params:jmap:principals",
         "urn:ietf:params:jmap:principals:availability", "urn:ietf:params:jmap:contacts"]


def raw(url, body=None, ctype="application/json", user=USER, pw=PW):
    r = urllib.request.Request(url, data=body, method="POST" if body is not None else "GET")
    r.add_header("Authorization", "Basic " + base64.b64encode(f"{user}:{pw}".encode()).decode())
    r.add_header("Host", "mail.example.test")
    if body is not None:
        r.add_header("Content-Type", ctype)
    with _opener.open(r, timeout=20) as resp:
        return json.loads(resp.read())


def jmap(calls, user=USER, pw=PW):
    body = {"using": USING, "methodCalls": calls}
    return raw(BASE + "/jmap/", json.dumps(body).encode(), user=user, pw=pw)["methodResponses"]


def session(user=USER, pw=PW):
    return raw(BASE + "/jmap/session", user=user, pw=pw)


def account(user=USER, pw=PW):
    return session(user, pw)["primaryAccounts"]["urn:ietf:params:jmap:mail"]


def mailboxes(user=USER, pw=PW):
    acct = account(user, pw)
    return jmap([["Mailbox/get", {"accountId": acct}, "m"]], user, pw)[0][1]["list"]


def deliver(sender, subject, to=USER, headers=None, body="Hello.\r\n"):
    """Delivers a message over SMTP, so that the recipient's Sieve script runs."""
    host, port = cfg["smtp"].split(":")
    extra = "".join(f"{k}: {v}\r\n" for k, v in (headers or {}).items())
    msg = (f"From: <{sender}>\r\nTo: {to}\r\nSubject: {subject}\r\n{extra}"
           f"Message-ID: <{time.time_ns()}@example.org>\r\nDate: {time.strftime('%a, %d %b %Y %H:%M:%S +0000', time.gmtime())}\r\n"
           f"Content-Type: text/plain\r\n\r\n{body}")
    end = time.time() + 120
    while True:
        try:
            with smtplib.SMTP(host, int(port), timeout=30) as s:
                s.sendmail(sender, [to], msg)
            return
        except smtplib.SMTPRecipientsRefused as e:
            code = next(iter(e.recipients.values()))[0]
            if code >= 500 or time.time() > end:
                raise
            time.sleep(5)  # 4xx, such as an inbound rate limit: try again


def find_email(subject, timeout=20, user=USER, pw=PW):
    """Waits until an email with this subject exists; returns it with its mailboxIds."""
    acct = account(user, pw)
    end = time.time() + timeout
    while True:
        r = jmap([["Email/query", {"accountId": acct, "filter": {"subject": subject}}, "q"],
                  ["Email/get", {"accountId": acct, "#ids": {"resultOf": "q", "name": "Email/query", "path": "/ids"},
                                 "properties": ["id", "subject", "mailboxIds"]}, "g"]], user, pw)
        found = [e for e in r[1][1]["list"] if e["subject"] == subject]
        if found:
            return found[0]
        if time.time() > end:
            raise AssertionError(f"no email {subject!r} after {timeout}s")
        time.sleep(0.5)


def import_email(sender, subject, headers=None, box="inbox", user=USER, pw=PW):
    """Puts a message straight into a mailbox (no Sieve, no rate limit). Returns its id."""
    acct = account(user, pw)
    boxes = {b["role"] or b["name"]: b["id"] for b in mailboxes(user, pw)}
    extra = "".join(f"{k}: {v}\r\n" for k, v in (headers or {}).items())
    msg = (f"From: <{sender}>\r\nTo: {user}\r\nSubject: {subject}\r\n{extra}"
           f"Message-ID: <{time.time_ns()}@example.org>\r\nContent-Type: text/plain\r\n\r\nHello.\r\n")
    up = raw(f"{BASE}/jmap/upload/{acct}/", msg.encode(), "message/rfc822", user=user, pw=pw)
    r = jmap([["Email/import", {"accountId": acct, "emails": {"0": {"blobId": up["blobId"], "mailboxIds": {boxes[box]: True}}}}, "i"]], user, pw)
    return r[0][1]["created"]["0"]["id"]
