"""Offline checks for the AppImage release metadata; no build tools or network."""
import contextlib
import hashlib
import io
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import package


class UpdateTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.image = Path(folder.name) / f"{package.BASE}.AppImage"
        self.image.write_bytes(b"R" * 2049)
        self.sidecar = self.image.with_suffix(".AppImage.zsync")
        digest = hashlib.sha1(self.image.read_bytes(), usedforsecurity=False).hexdigest()
        self.header = (
            f"zsync: 0.6.2\nFilename: {self.image.name}\nMTime: Wed, 16 Dec 2026 10:11:12 +0000\n"
            f"Blocksize: 2048\nLength: 2049\nHash-Lengths: 2,2,4\n"
            f"URL: {package.IMAGE_URL}\nSHA-1: {digest}"
        ).encode("ascii")
        # Two six-byte rows; embedded blank lines must not be interpreted as headers.
        self.body = b"\n\n" + b"\x00\n\n\xfe\xff\x00" * 2

    def test_release_source_is_stable_and_version_specific(self):
        self.assertEqual(package.UPDATE_INFO,
                         f"gh-releases-zsync|dmitrykalinin5|RPaint|latest|RPaint-*-{package.ARCH}.AppImage.zsync")
        self.assertEqual(package.IMAGE_URL,
                         f"https://github.com/dmitrykalinin5/RPaint/releases/download/v{package.VERSION}/{self.image.name}")

    def test_normalizes_wall_clock_only(self):
        self.sidecar.write_bytes(self.header + self.body)
        with patch.object(package, "EPOCH", 0):
            self.assertEqual(package.prepare_zsync(self.image), self.sidecar)
            expected = self.header.replace(b"Wed, 16 Dec 2026 10:11:12", b"Thu, 01 Jan 1970 00:00:00")
            self.assertEqual(self.sidecar.read_bytes(), expected + self.body)
            package.prepare_zsync(self.image)
            self.assertEqual(self.sidecar.read_bytes(), expected + self.body)

    def test_rejects_bad_metadata_and_incomplete_block_table(self):
        data = self.header + self.body
        for bad in (
            data.replace(b"github.com", b"example.org"),
            data.replace(b"https://", b"http://"),
            data.replace(b"Filename: ", b"Filename: old-"),
            data.replace(b"2049", b"2048"),
            data.replace(b"SHA-1: ", b"SHA-1: 0"),
            data.replace(b"URL: ", b"URL: https://example.org\nURL: "),
            data.replace(b"Blocksize: 2048", b"Blocksize: 0"),
            data.replace(b"Hash-Lengths: 2,2,4", b"Hash-Lengths: 2,2,0"),
            data.replace(b"Hash-Lengths: 2,2,4", b"Hash-Lengths: oops"),
            self.header,
            data[:-1],
            data + b"x",
        ):
            with self.subTest(data=bad):
                self.sidecar.write_bytes(bad)
                with self.assertRaises(ValueError):
                    package.prepare_zsync(self.image)
                self.assertEqual(self.sidecar.read_bytes(), bad)

    def test_rejects_changed_input_even_at_same_size(self):
        self.sidecar.write_bytes(self.header + self.body)
        self.image.write_bytes(b"Q" * 2049)
        with self.assertRaises(ValueError):
            package.prepare_zsync(self.image)

    def test_incompatible_options_fail_before_build_or_download(self):
        for version, fmt, reason in (
            ("1.2.3", "flatpak", "requires an AppImage"),
            ("1.2.3-beta.1", "appimage", "stable X.Y.Z"),
            ("1.2.3+local", "both", "stable X.Y.Z"),
        ):
            argv = ["package.py", "--download-tools", "--appimage-updates", "--format", fmt]
            stderr = io.StringIO()
            with self.subTest(version=version, fmt=fmt):
                with (
                    patch.object(package, "VERSION", version),
                    patch.object(sys, "argv", argv),
                    contextlib.redirect_stderr(stderr),
                    patch.object(package, "prepare_tool") as prepare,
                    self.assertRaises(SystemExit) as exc,
                ):
                    package.main()
                self.assertEqual(exc.exception.code, 2)
                self.assertIn(reason, stderr.getvalue())
                prepare.assert_not_called()


if __name__ == "__main__":
    unittest.main()
