"""Exercise runtime packaging without downloading or executing a JDK."""

import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
TARGET = "x86_64-pc-windows-msvc"


class PackagingTest(unittest.TestCase):
    def setUp(self):
        workspace = tempfile.TemporaryDirectory()
        self.addCleanup(workspace.cleanup)
        self.root = Path(workspace.name)
        self.script = self.root / "script/prepare-code-quality"
        self.script.parent.mkdir()
        shutil.copyfile(ROOT / "script/prepare-code-quality", self.script)
        self.sources = self.root / "tooling/code_quality"
        self.sources.mkdir(parents=True)
        shutil.copyfile(ROOT / "tooling/code_quality/runtimes.json", self.sources / "runtimes.json")
        self.output = self.root / "jdtls-jdk"
        self.cache = self.root / "target/code-quality-cache"
        self.cache.mkdir(parents=True)
        self.pin_runtime()

    def pin_runtime(self, version="25.0.1", arch="x86_64", compiler=True):
        archive = self.root / "jdk.zip"
        with zipfile.ZipFile(archive, "w") as package:
            package.writestr("jdk/bin/java.exe", b"java")
            if compiler:
                package.writestr("jdk/bin/javac.exe", b"javac")
            package.writestr("jdk/lib/modules", b"modules")
            package.writestr("jdk/legal/java.base/LICENSE", b"license")
            package.writestr("jdk/release", f'JAVA_VERSION="{version}"\nOS_ARCH="{arch}"\nOS_NAME="Windows"\n')
        checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
        self.archive = self.cache / checksum
        archive.replace(self.archive)
        pin = {"url": "https://example.invalid/jdk.zip", "sha256": checksum}
        (self.sources / "jdtls-runtimes.json").write_text(json.dumps({TARGET: pin}))

    def prepare(self, *flags, success=True):
        result = subprocess.run(
            [sys.executable, self.script, "--offline", "--target", TARGET, "--output", self.output, *flags],
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return result.stderr

    def test_independent_manifest_and_safe_replacement(self):
        self.prepare("--jdtls-jdk")
        self.prepare("--jdtls-jdk", "--verify-only")
        self.prepare("--verify-only", success=False)
        compiled = self.output / "bin/javac.exe"
        compiled.write_bytes(b"tampered")
        self.assertIn("bin/javac.exe", self.prepare("--jdtls-jdk", "--verify-only", success=False))
        self.prepare("--jdtls-jdk")
        self.assertEqual(compiled.read_bytes(), b"javac")
        unrelated = self.output / "unrelated"
        unrelated.write_bytes(b"preserve")
        self.prepare("--jdtls-jdk", success=False)
        self.assertEqual(unrelated.read_bytes(), b"preserve")

    def test_jdk_verification_uses_only_its_own_pins(self):
        (self.sources / "runtimes.json").rename(self.root / "unused.json")
        self.prepare("--jdtls-jdk")
        self.pin_runtime(version="25.0.2")
        self.assertIn("Unexpected JDT LS JDK pin", self.prepare("--jdtls-jdk", "--verify-only", success=False))

    def test_invalid_jdk_does_not_replace_existing_bundle(self):
        self.prepare("--jdtls-jdk")
        previous = (self.output / "manifest.json").read_bytes()
        self.archive.write_bytes(b"wrong hash")
        self.assertIn("Invalid cache entry", self.prepare("--jdtls-jdk", success=False))
        for invalid in [dict(version="21"), dict(arch="aarch64"), dict(compiler=False)]:
            with self.subTest(invalid=invalid):
                self.pin_runtime(**invalid)
                self.prepare("--jdtls-jdk", success=False)
                self.assertEqual((self.output / "manifest.json").read_bytes(), previous)

    def test_analyzer_manifest_is_separate(self):
        self.output.mkdir()
        (self.output / "bridge.jar").write_bytes(b"bridge")
        files = {"bridge.jar": hashlib.sha256(b"bridge").hexdigest()}
        (self.output / "manifest.json").write_text(json.dumps({"version": 1, "files": files}))
        self.prepare("--verify-only")
        self.prepare("--local-runtime", "--verify-only")
        self.prepare("--jdtls-jdk", success=False)
        self.prepare("--verify-only")


if __name__ == "__main__":
    unittest.main()
