"""Simulated failures at the HTTP boundary; no sockets are used here."""
from pathlib import Path
import runpy
import unittest
from unittest.mock import Mock, patch

FETCH = runpy.run_path(Path(__file__).parents[1] / "src/public_fetch.py")["fetch"]
REVISION = "a" * 40
HUB = f"https://huggingface.co/example/model/resolve/{REVISION}/asset.onnx"


class PublicTransport(unittest.TestCase):
    def test_offline(self):
        request = Mock(side_effect=OSError("network unreachable"))
        with patch.dict(FETCH.__globals__, request=request), self.assertRaises(OSError):
            FETCH(HUB, REVISION, 1)
        request.assert_called_once_with(HUB)

    def test_untrusted_redirects(self):
        for url in [
            "https://evil.example/asset",
            "https://us.aws.cdn.hf.co.evil.example/asset",
            "https://user@us.aws.cdn.hf.co/asset",
            "http://us.aws.cdn.hf.co/asset",
            "/unrelated",
        ]:
            with self.subTest(url=url):
                self.assert_rejected_redirect(HUB, REVISION, url)

    def test_crates_never_redirect(self):
        self.assert_rejected_redirect("https://static.crates.io/crates/sample/sample-1.0.0.crate", "",
                                      "https://static.crates.io/alternate")

    def assert_rejected_redirect(self, origin, revision, location):
        headers = {"Location": location, "X-Repo-Commit": revision, "ETag": REVISION}
        response = Mock(status=307)
        response.getheader.side_effect = headers.get
        request = Mock(return_value=(Mock(), response))
        with patch.dict(FETCH.__globals__, request=request), self.assertRaises(ValueError):
            FETCH(origin, revision, 1)
        request.assert_called_once_with(origin)


if __name__ == "__main__":
    unittest.main()
