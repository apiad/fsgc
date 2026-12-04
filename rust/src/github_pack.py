"""Fetch one shallow pack without Git configuration or negotiation haves."""
import ssl
import sys
import urllib.request


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def packet(data):
    return f"{len(data) + 4:04x}".encode() + data


url, oid, cap = sys.argv[1:]
oid = oid.encode("ascii")
cap = int(cap)
request = urllib.request.Request(
    url + "/git-upload-pack",
    packet(b"want " + oid + b"\n") + packet(b"deepen 1\n") + b"0000" + packet(b"done\n"),
    {"Content-Type": "application/x-git-upload-pack-request"},
)
client = urllib.request.build_opener(
    urllib.request.ProxyHandler({}),
    urllib.request.HTTPSHandler(context=ssl.create_default_context()),
    NoRedirect(),
)
with client.open(request, timeout=8) as response:
    if response.headers.get_content_type() != "application/x-git-upload-pack-result":
        sys.exit(1)
    data = response.read(cap + 1)
    if len(data) > cap:
        sys.exit(1)
for prefix in (packet(b"shallow " + oid) + b"0000", b"0000"):
    if data.startswith(prefix + b"0008NAK\nPACK"):
        sys.stdout.buffer.write(data[len(prefix) + 8 :])
        break
else:
    sys.exit(1)
