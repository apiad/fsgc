"""Bound the requests, bodies and ref framing at the Git transport boundary."""

import http.client
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from unittest.mock import Mock, patch

spec = spec_from_file_location("github_pack", Path(__file__).parents[1] / "src" / "github_pack.py")
transport = module_from_spec(spec)
spec.loader.exec_module(transport)
URL = "https://github.com/test/repo.git"
OID = b"f" * 40
BRANCH = b"refs/heads/main"
REF = transport.packet(OID + b" " + BRANCH + b"\n")


class Transport(unittest.TestCase):
    def request(self, data, status=200, *, branch=BRANCH, cap=None, content_type=None):
        if cap is None:
            cap = len(data)
        client = Mock()
        response = client.getresponse.return_value
        response.status = status
        response.headers.get_content_type.return_value = content_type or "application/x-git-upload-pack-result"
        response.getheader.return_value = "identity"
        response.read.side_effect = lambda limit: data[:limit]
        with patch.object(http.client, "HTTPSConnection", return_value=client) as connect:
            try:
                transport.request(URL, OID, cap, branch)
            finally:
                connect.assert_called_once_with("github.com", timeout=8)
                client.close.assert_called_once()
                self.assertEqual(client.request.call_count, 1)
                method, target, request, headers = client.request.call_args.args
                self.assertEqual((method, target), ("POST", "/test/repo.git/git-upload-pack"))
                if branch is not None:
                    self.assertEqual(headers["Git-Protocol"], "version=2")
                    self.assertEqual(request, b"0014command=ls-refs\n0001"
                                     b"001fref-prefix refs/heads/main\n0000")
                else:
                    self.assertNotIn("Git-Protocol", headers)
                    self.assertNotIn(b"have ", request)
                if status == 200 and content_type is None:
                    response.read.assert_called_once_with(cap + 1)
                else:
                    response.read.assert_not_called()

    def test_exact_ref_and_single_request(self):
        self.request(REF + b"0000")

    def test_duplicates_mismatch_and_malformed_packets(self):
        for data in (REF * 2 + b"0000", b"0000", REF,
                     REF.replace(OID, b"a" * 40) + b"0000",
                     REF + b"0000more"):
            with self.subTest(data=data), self.assertRaises(ValueError):
                self.request(data)

    def test_ref_and_pack_body_caps(self):
        for data, branch in ((REF + b"0000", BRANCH), (b"00000008NAK\nPACK", None)):
            with self.subTest(branch=branch), self.assertRaisesRegex(ValueError, "byte budget"):
                self.request(data, branch=branch, cap=len(data) - 1)

    def test_redirect_and_type_rejected_before_body(self):
        for status in (301, 302, 307, 401, 503):
            with self.subTest(status=status), self.assertRaises(ValueError):
                self.request(REF + b"0000", status)
        with self.assertRaises(ValueError):
            self.request(b"html", content_type="text/html")

    def test_pack_writes_only_pack(self):
        with patch.object(transport.sys, "stdout") as stdout:
            self.request(b"00000008NAK\nPACKdata", branch=None)
        stdout.buffer.write.assert_called_once_with(b"PACKdata")


if __name__ == "__main__":
    unittest.main()
