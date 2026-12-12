"""Offline checks for the publishing job. Run with Python 3.11 or newer."""

from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase, main
from unittest.mock import patch
import os
import runpy


class ReleaseTest(TestCase):
    def setUp(self):
        self.release = runpy.run_path(str(Path(__file__).with_name("luma-release")))
        self.directory = Path(self.enterContext(TemporaryDirectory()))
        for name in self.release["EXPECTED"]:
            (self.directory / name).write_bytes(name.encode())

    def test_incomplete_or_extra_assets_are_rejected(self):
        self.assertEqual(len(self.release["EXPECTED"]), 6)
        missing = self.directory / "Luma-x86_64.exe"
        missing.unlink()
        with self.assertRaises(SystemExit):
            self.release["prepare_assets"](self.directory)
        missing.touch()
        with self.assertRaises(SystemExit):
            self.release["prepare_assets"](self.directory)
        missing.write_bytes(b"installer")
        (self.directory / "unexpected").touch()
        with self.assertRaises(SystemExit):
            self.release["prepare_assets"](self.directory)

    def test_only_verified_drafts_get_tagged(self):
        for corrupt in (True, False):
            with self.subTest(corrupt=corrupt):
                calls = []
                draft = {}

                def api(path, method="GET", **body):
                    calls.append((path, method))
                    if path == "releases":
                        draft.update(body, id=123)
                        return draft
                    if path == "releases/123" and method == "GET":
                        assets = [
                            dict(name=file.name, size=file.stat().st_size, state="uploaded",
                                 digest="sha256:" + self.release["digest"](file))
                            for file in self.directory.iterdir()
                        ]
                        self.assertEqual(len(assets), 7)
                        if corrupt:
                            assets[0]["digest"] = None
                        return dict(draft, assets=assets)
                    if path == "git/refs":
                        self.assertEqual(body, dict(ref="refs/tags/v1.2.3", sha="commit"))
                        return {"object": {"sha": body["sha"]}}
                    if path == "releases/123" and method == "PATCH":
                        self.assertFalse(body["draft"])
                        return dict(draft, draft=False, html_url="release")
                    self.assertEqual(path, "releases/latest")
                    return draft

                publish = self.release["publish"]
                with patch.dict(publish.__globals__, api=api), patch("subprocess.run"), \
                        patch.dict(os.environ, GITHUB_RUN_ID="1", GITHUB_ACTOR="tester"):
                    if corrupt:
                        with self.assertRaises(SystemExit):
                            publish("v1.2.3", "commit", self.directory)
                        self.assertEqual(calls, [("releases", "POST"), ("releases/123", "GET")])
                    else:
                        publish("v1.2.3", "commit", self.directory)
                        self.assertEqual(calls[-3:], [
                            ("git/refs", "POST"), ("releases/123", "PATCH"), ("releases/latest", "GET")
                        ])
                (self.directory / "SHA256SUMS").unlink()


if __name__ == "__main__":
    main()
