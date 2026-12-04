"""One direct HTTPS request per Git tip or shallow-pack probe."""
import http.client
import sys
from urllib.parse import urlsplit


def packet(data):
    return f"{len(data) + 4:04x}".encode() + data


def advertised_tip(data, oid, branch):
    offset = 0
    found = None
    while offset + 4 <= len(data):
        length = data[offset:offset + 4]
        if length == b"0000":
            return offset + 4 == len(data) and found == oid
        if any(char not in b"0123456789abcdef" for char in length):
            return False
        size = int(length, 16)
        if not 4 < size <= len(data) - offset:
            return False
        line = data[offset + 4:offset + size].rstrip(b"\n")
        commit, _, ref = line.partition(b" ")
        if ref == branch:
            if found is not None:
                return False
            found = commit
        offset += size
    return False


def request(url, oid, cap, branch=None):
    endpoint = urlsplit(url)
    if endpoint.scheme != "https" or endpoint.netloc != "github.com" or endpoint.query or endpoint.fragment:
        raise ValueError("unsupported Git endpoint")
    connection = http.client.HTTPSConnection("github.com", timeout=8)
    try:
        headers = {"Content-Type": "application/x-git-upload-pack-request",
                   "Cache-Control": "no-cache"}
        if branch is not None:
            headers["Git-Protocol"] = "version=2"
            body = packet(b"command=ls-refs\n") + b"0001" + packet(b"ref-prefix " + branch + b"\n") + b"0000"
        else:
            body = packet(b"want " + oid + b"\n") + packet(b"deepen 1\n") + b"0000" + packet(b"done\n")
        connection.request("POST", endpoint.path + "/git-upload-pack", body, headers)
        response = connection.getresponse()
        if (response.status != 200 or response.headers.get_content_type() != "application/x-git-upload-pack-result"
                or response.getheader("Content-Encoding", "identity") != "identity"):
            raise ValueError("unsupported Git response")
        data = response.read(cap + 1)
        if len(data) > cap:
            raise ValueError("response over byte budget")
        if branch is not None:
            if not advertised_tip(data, oid, branch):
                raise ValueError("tip absent, ambiguous or different")
            return
        for prefix in (packet(b"shallow " + oid) + b"0000", b"0000"):
            if data.startswith(prefix + b"0008NAK\nPACK"):
                sys.stdout.buffer.write(data[len(prefix) + 8:])
                return
        raise ValueError("unsupported Git pack framing")
    finally:
        connection.close()


if __name__ == "__main__":
    url, oid, cap, *branch = sys.argv[1:]
    try:
        request(url, oid.encode("ascii"), int(cap), *[value.encode("ascii") for value in branch])
    except (ValueError, OSError, http.client.HTTPException):
        sys.exit(1)
