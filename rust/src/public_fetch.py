"""Embedded anonymous transport. Inputs come from validated cache coordinates."""
import hashlib
import http.client
import re
import sys
from urllib.parse import urljoin, urlsplit


def request(url):
    endpoint = urlsplit(url)
    connection = http.client.HTTPSConnection(endpoint.hostname, timeout=5)
    target = endpoint.path + ("?" + endpoint.query if endpoint.query else "")
    connection.request("GET", target, headers={"Cache-Control": "no-cache"})
    return connection, connection.getresponse()


def fetch(url, revision, size):
    connection, response = request(url)
    etag = "-"
    if revision:
        if response.getheader("X-Repo-Commit") != revision:
            raise ValueError("revision")
        etag = response.getheader("X-Linked-Etag") or response.getheader("ETag", "")
        etag = etag.strip('"')
        if not re.fullmatch(r"[a-f0-9]{40}|[a-f0-9]{64}", etag):
            raise ValueError("etag")
        linked_size = response.getheader("X-Linked-Size")
        if linked_size is not None and linked_size != str(size):
            raise ValueError("linked size")
        if response.status in (302, 307):
            location = response.getheader("Location", "")
            if not location or any(ord(char) <= 32 or ord(char) >= 127 for char in location):
                raise ValueError("location")
            destination = urlsplit(urljoin(url, location))
            if (
                destination.scheme != "https"
                or destination.netloc not in ("huggingface.co", "cas-bridge.xethub.hf.co", "us.aws.cdn.hf.co")
                or (destination.netloc == "huggingface.co"
                    and not destination.path.startswith("/api/resolve-cache/models/"))
                or destination.fragment
            ):
                raise ValueError("redirect")
            connection.close()
            connection, response = request(destination.geturl())
    if response.status != 200 or response.getheader("Content-Encoding", "identity") != "identity":
        raise ValueError("response")
    length = response.getheader("Content-Length")
    if length is not None and length != str(size):
        raise ValueError("length")
    digest = hashlib.sha256()
    remaining = size
    while remaining:
        block = response.read(min(remaining, 128 * 1024))
        if not block:
            raise ValueError("short body")
        digest.update(block)
        remaining -= len(block)
    if response.read(1):
        raise ValueError("long body")
    connection.close()
    print(digest.hexdigest(), etag)


if __name__ == "__main__":
    try:
        fetch(sys.argv[1], sys.argv[2], int(sys.argv[3]))
    except (ValueError, OSError, http.client.HTTPException):
        sys.exit(1)
