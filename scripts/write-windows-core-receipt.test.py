# SPDX-License-Identifier: Apache-2.0
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from zipfile import ZipFile


SCRIPT = Path(__file__).with_name("write-windows-core-receipt.py").resolve()


class WindowsCoreReceiptTests(unittest.TestCase):
    def setUp(self):
        fixture = tempfile.TemporaryDirectory()
        self.addCleanup(fixture.cleanup)
        self.directory = Path(fixture.name)
        self.git("init", "-q")
        self.git("config", "user.name", "Synthetic fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.tracked = self.directory / "fixture.txt"
        self.tracked.write_text("synthetic\n", encoding="utf-8")
        self.git("add", "fixture.txt")
        self.git("commit", "-qm", "fixture")
        self.commit = self.git("rev-parse", "HEAD").strip()
        self.binary = self.directory / "aioncore.exe"
        self.binary.write_bytes(b"synthetic-not-a-real-executable")
        self.target = "x86_64-pc-windows-msvc"
        self.archive = self.directory / f"aioncore-{self.commit[:10]}-{self.target}.zip"
        self.receipt = self.directory / "aioncore-build.json"
        self.env = {
            **os.environ,
            "GITHUB_REPOSITORY": "Fixture/Private-Core",
            "GITHUB_RUN_ID": "314",
            "GITHUB_RUN_ATTEMPT": "2",
            "GITHUB_SHA": "0" * 40,  # Workflow ref is intentionally not the checkout commit.
        }
        self.write_archive()

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.directory, text=True)

    def write_archive(self, contents=None, extra=False):
        with ZipFile(self.archive, "w") as zipped:
            zipped.writestr("aioncore.exe", self.binary.read_bytes() if contents is None else contents)
            if extra:
                zipped.writestr("unexpected.txt", "not the Core executable")

    def cli(self):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--binary", str(self.binary),
             "--archive", str(self.archive), "--target", self.target],
            cwd=self.directory,
            env=self.env,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_uses_the_actual_checkout_not_the_workflow_ref(self):
        result = self.cli()
        self.assertEqual(result.returncode, 0, result.stderr)
        receipt = json.loads(self.receipt.read_text(encoding="utf-8"))
        self.assertEqual(receipt, {
            "schemaVersion": 1,
            "repository": "fixture/private-core",
            "runId": "314",
            "runAttempt": "2",
            "commit": self.commit,
            "target": self.target,
            "archive": {"name": self.archive.name, "sha256": hashlib.sha256(self.archive.read_bytes()).hexdigest()},
            "binary": {"name": "aioncore.exe", "sha256": hashlib.sha256(self.binary.read_bytes()).hexdigest()},
        })

    def test_rejects_mismatched_archived_exe(self):
        self.write_archive(b"another executable")
        result = self.cli()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match the compiled executable", result.stderr)
        self.assertFalse(self.receipt.exists())

    def test_rejects_extra_archive_entry(self):
        self.write_archive(extra=True)
        result = self.cli()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exactly one", result.stderr)
        self.assertFalse(self.receipt.exists())

    def test_rejects_dirty_source(self):
        self.tracked.write_text("changed\n", encoding="utf-8")
        result = self.cli()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("modified tracked source", result.stderr)
        self.assertFalse(self.receipt.exists())

    def test_rejects_archive_with_wrong_commit_prefix(self):
        bad = self.directory / f"aioncore-0000000000-{self.target}.zip"
        self.archive.rename(bad)
        self.archive = bad
        result = self.cli()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match the checked-out", result.stderr)
        self.assertFalse(self.receipt.exists())


if __name__ == "__main__":
    unittest.main()
