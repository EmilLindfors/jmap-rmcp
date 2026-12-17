#!/usr/bin/env python3
"""get_attachment on PDFs: a PDF with a text layer comes back as its text, a scan as the file itself
(an embedded resource), and a PDF sent as application/octet-stream is known by its name."""
import base64, json, sys, time
sys.path.insert(0, '.')
from mcp import Mcp, text
import jm

m = Mcp("http://127.0.0.1:8090/mcp", "test-token-0123456789abcdef")
m.init({})


def pdf(content):
    """A one-page PDF drawing `content`, with Helvetica as /F1 and a 2x2 image as /Im1."""
    objs = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 6 0 R"
        b" /Resources << /Font << /F1 4 0 R >> /XObject << /Im1 5 0 R >> >> >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        b"<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray"
        b" /BitsPerComponent 8 /Length 4 >>\nstream\n\x00\xff\xff\x00\nendstream",
        b"<< /Length %d >>\nstream\n" % len(content) + content + b"\nendstream",
    ]
    out, offsets = b"%PDF-1.5\n", []
    for i, obj in enumerate(objs, 1):
        offsets.append(len(out))
        out += b"%d 0 obj\n" % i + obj + b"\nendobj\n"
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objs) + 1)
    out += b"".join(b"%010d 00000 n \n" % off for off in offsets)
    out += b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objs) + 1, xref)
    return out


KID = "0012345678903"
invoice = pdf(b"BT /F1 12 Tf 72 720 Td (Invoice 4711 from Example AS. Amount due NOK 1234.50 by "
              b"2027-01-31, KID " + KID.encode() + b", account 1234.56.78903.) Tj ET")
scan = pdf(b"q 500 0 0 700 50 50 cm /Im1 Do Q")


def part(name, ctype, data):
    b64 = base64.encodebytes(data).decode().replace("\n", "\r\n")
    return (f"--b1\r\nContent-Type: {ctype}; name=\"{name}\"\r\nContent-Transfer-Encoding: base64\r\n"
            f"Content-Disposition: attachment; filename=\"{name}\"\r\n\r\n{b64}")


subject = f"Your invoice {time.time_ns()}"
msg = (f"From: <billing@example.org>\r\nTo: {jm.USER}\r\nSubject: {subject}\r\n"
       f"Message-ID: <{time.time_ns()}@example.org>\r\nMIME-Version: 1.0\r\n"
       "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n"
       "--b1\r\nContent-Type: text/plain\r\n\r\nThe invoice is attached.\r\n"
       + part("invoice.pdf", "application/pdf", invoice)
       + part("scan.pdf", "application/pdf", scan)
       + part("ticket.PDF", "application/octet-stream", invoice)
       + "--b1--\r\n")
acct = jm.account()
inbox = next(b["id"] for b in jm.mailboxes() if b["role"] == "inbox")
up = jm.raw(f"{jm.BASE}/jmap/upload/{acct}/", msg.encode(), "message/rfc822")
r = jm.jmap([["Email/import", {"accountId": acct, "emails": {"0": {"blobId": up["blobId"], "mailboxIds": {inbox: True}}}}, "i"]])
email_id = r[0][1]["created"]["0"]["id"]

full = json.loads(text(m.call("get_email", {"id": email_id})))
atts = {a["name"]: a for a in full["attachments"]}
assert set(atts) == {"invoice.pdf", "scan.pdf", "ticket.PDF"}, atts


def get(name):
    r = m.call("get_attachment", {"email_id": email_id, "attachment_id": atts[name]["id"]})
    print(f"== get_attachment {name} error={r.get('isError')}\n{text(r)[:800]}")
    assert not r.get("isError"), f"{name} failed"
    return r


# A text layer comes back as text, with the KID exact.
r = get("invoice.pdf")
got = json.loads(text(r))
assert got["read"] == "the PDF's text layer", got
assert got["pages"] == 1 and KID in got["content"], got
assert "location" not in got, got

# A PDF typed application/octet-stream is known by its name.
got = json.loads(text(get("ticket.PDF")))
assert got["read"] == "the PDF's text layer" and KID in got["content"], got

# A scan comes back as the file itself, named by a URI that is not its download link.
r = get("scan.pdf")
note = json.loads(r["content"][0]["text"])
assert "no text layer" in note["read"], note
files = [c for c in r["content"] if c["type"] == "resource"]
assert len(files) == 1, r["content"]
res = files[0]["resource"]
assert res["mimeType"] == "application/pdf", res
assert res["uri"] == "jmap-mcp://attachment/scan.pdf", res["uri"]
assert base64.b64decode(res["blob"]) == scan

print("pdf: done")
