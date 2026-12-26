"""Tests for check_release_assets.py. Offline, with throwaway Ed25519 keys only.

Run from the repository root:  python3 -m unittest discover -s tools -v

Set BACKTRACKING_RELEASE_ASSETS to a folder of real v0.2.3 transition builds to also
check those. Set BACKTRACKING_NEW_PUBLIC_KEY and BACKTRACKING_OLD_PUBLIC_KEY
to the corresponding public key files. The folder is only read; every change is made to a temporary copy.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.dont_write_bytecode = True

from sign_backtracking_update import PLATFORMS, public_key, sign  # noqa: E402


TOOL = Path(__file__).resolve().parent / "check_release_assets.py"
VERSION = "0.2.3"
REQUIRED = ("windows-x64", "macos-arm64")
OPTIONAL = "macos-x64"
FORBIDDEN_GH_FLAGS = ("-X", "-f", "-F", "--field", "--raw-field", "--input")

def update_names(platform):
    """(payload, manifest, signature), spelled out here rather than taken from the tool."""
    base = f"Backtracking-update-{platform}"
    return base + PLATFORMS[platform][0], base + ".json", base + ".json.sig"


REQUIRED_NAMES = tuple(name for platform in REQUIRED for name in update_names(platform))


def temporary_folder(test_class_or_case):
    """Make a temporary folder that is removed after the test or the test class."""
    temp = tempfile.TemporaryDirectory(prefix="backtracking-test-")
    if isinstance(test_class_or_case, type):
        test_class_or_case.addClassCleanup(temp.cleanup)
    else:
        test_class_or_case.addCleanup(temp.cleanup)
    return Path(temp.name)


def generate_key(folder, name):
    path = folder / f"{name}.pem"
    subprocess.run(
        ["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(path)],
        check=True, capture_output=True,
    )
    public = folder / f"{name}.hex"
    public.write_text(public_key(path) + "\n", encoding="utf-8")
    return path, public


def write_payload(folder, platform):
    """Write the smallest payload that passes the file format check."""
    path = folder / update_names(platform)[0]
    if path.suffix == ".zip":
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr("Backtracking.app/Contents/Info.plist", f"test {platform} " * 32)
    else:
        data = bytearray(512)
        data[:2] = b"MZ"
        data[0x3C:0x40] = (0x40).to_bytes(4, "little")
        data[0x40:0x46] = b"PE\0\0\x64\x86"
        path.write_bytes(bytes(data))
    return path


def flip_byte(path):
    data = bytearray(path.read_bytes())
    data[len(data) // 2] ^= 0x01
    path.write_bytes(bytes(data))


def run_tool(*arguments, env=None):
    environment = dict(os.environ if env is None else env)
    environment["PYTHONDONTWRITEBYTECODE"] = "1"
    return subprocess.run(
        [sys.executable, str(TOOL), *map(str, arguments)],
        capture_output=True, text=True, encoding="utf-8", env=environment, timeout=120,
    )


class ToolAssertions(unittest.TestCase):
    def assert_status(self, result, status):
        self.assertEqual(
            result.returncode, status,
            f"exit {result.returncode}, expected {status}\n"
            f"--- stdout ---\n{result.stdout}--- stderr ---\n{result.stderr}",
        )

    def failures(self, result):
        return [line for line in result.stdout.splitlines() if line.startswith("FAIL ")]

    def assert_failure(self, result, *fragments):
        """Exit 1 and one FAIL line that holds every fragment."""
        self.assert_status(result, 1)
        self.assertTrue(
            any(all(fragment in line for fragment in fragments) for line in self.failures(result)),
            f"no FAIL line with {fragments}\n{result.stdout}",
        )
        self.assertNotIn("PASSED", result.stdout)

    def assert_missing(self, result, *names):
        """Exit 1 and the only failures are these missing files."""
        self.assert_status(result, 1)
        expected = []
        for name in names:
            platform = next(p for p in PLATFORMS if name in update_names(p))
            expected.append(f"FAIL {platform}: missing {name}")
        self.assertCountEqual(self.failures(result), expected)

    def assert_corruption_reported(self, result, platform, name):
        payload, manifest, signature = update_names(platform)
        if name == payload:
            self.assert_failure(result, f"FAIL {platform}:", payload, manifest, "has sha256")
        else:
            self.assert_failure(result, f"FAIL {platform}:", f"{signature} does not verify {manifest}")


class SyntheticReleaseTests(ToolAssertions):
    @classmethod
    def setUpClass(cls):
        root = temporary_folder(cls)
        cls.private_key, cls.public_key_file = generate_key(root, "release")
        _, cls.other_key_file = generate_key(root, "other")
        cls.signed = root / "signed"
        cls.signed.mkdir()
        for platform in PLATFORMS:
            payload = write_payload(cls.signed, platform)
            sign(cls.private_key, platform, VERSION, payload)

    def release(self, *platforms):
        """A fresh copy of the signed update files for some platforms."""
        folder = temporary_folder(self)
        for platform in platforms or REQUIRED:
            for name in update_names(platform):
                shutil.copyfile(self.signed / name, folder / name)
        return folder

    def check(self, folder, version=VERSION, key=None):
        return run_tool(version, "--dir", folder, "--public-key", key or self.public_key_file)

    def resign(self, manifest):
        """Sign a manifest as it stands, which sign() cannot do for a wrong one."""
        signature = manifest.with_name(manifest.name + ".sig")
        subprocess.run(
            ["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", str(self.private_key),
             "-in", str(manifest), "-out", str(signature)],
            check=True, capture_output=True,
        )

    def test_complete_release_passes(self):
        folder = self.release()
        for version in (VERSION, f"v{VERSION}"):
            with self.subTest(version=version):
                result = self.check(folder, version)
                self.assert_status(result, 0)
                self.assertEqual(self.failures(result), [])
                for platform in REQUIRED:
                    self.assertIn(f"OK   {platform}:", result.stdout)
                self.assertIn(f"SKIP {OPTIONAL}:", result.stdout)
                self.assertIn("PASSED", result.stdout)

    def test_installers_without_update_files_fail(self):
        # What the public v0.2.0 to v0.2.2 releases look like.
        folder = temporary_folder(self)
        for name in ("Backtracking-0.2.2-Windows-x64-Setup.exe", "Backtracking-0.2.2-macOS-arm64.dmg"):
            (folder / name).write_bytes(b"installer")
        result = self.check(folder, "0.2.2")
        self.assert_missing(result, *REQUIRED_NAMES)
        self.assertIn("FAILED: 6 problem(s)", result.stdout)

    def test_each_missing_update_file_fails(self):
        for name in REQUIRED_NAMES:
            with self.subTest(name=name):
                folder = self.release()
                (folder / name).unlink()
                self.assert_missing(self.check(folder), name)

    def test_each_corrupted_update_file_fails(self):
        for platform in REQUIRED:
            for name in update_names(platform):
                with self.subTest(name=name):
                    folder = self.release()
                    flip_byte(folder / name)
                    self.assert_corruption_reported(self.check(folder), platform, name)

    def test_manifest_change_that_keeps_every_field_fails_the_signature(self):
        for platform in REQUIRED:
            with self.subTest(platform=platform):
                folder = self.release()
                _, manifest_name, signature_name = update_names(platform)
                with (folder / manifest_name).open("ab") as stream:
                    stream.write(b" ")
                result = self.check(folder)
                self.assert_status(result, 1)
                self.assertEqual(self.failures(result), [
                    f"FAIL {platform}: {signature_name} does not verify {manifest_name} with the public key"
                ])

    def test_each_empty_update_file_fails(self):
        for platform in REQUIRED:
            for name in update_names(platform):
                with self.subTest(name=name):
                    folder = self.release()
                    (folder / name).write_bytes(b"")
                    self.assert_failure(self.check(folder), f"FAIL {platform}: empty file {name}")

    def test_wrong_public_key_fails(self):
        repository_key = TOOL.parent.parent / "desktop" / "update-public-key.hex"
        self.assertTrue(repository_key.is_file(), repository_key)
        folder = self.release()
        cases = {
            "another key": self.check(folder, key=self.other_key_file),
            "repository default": run_tool(VERSION, "--dir", folder),
        }
        for label, result in cases.items():
            with self.subTest(label):
                self.assert_status(result, 1)
                for platform in REQUIRED:
                    _, manifest, signature = update_names(platform)
                    self.assert_failure(result, f"FAIL {platform}: {signature} does not verify {manifest}")

    def test_version_that_differs_from_the_manifests_fails(self):
        result = self.check(self.release(), "0.2.4")
        for platform in REQUIRED:
            self.assert_failure(
                result, f"FAIL {platform}:", update_names(platform)[1], 'has version "0.2.3"', 'expected "0.2.4"')

    def test_correctly_signed_manifest_with_wrong_facts_fails(self):
        for platform in REQUIRED:
            payload_name, manifest_name, _ = update_names(platform)
            size = (self.signed / payload_name).stat().st_size
            other = next(p for p in REQUIRED if p != platform)
            wrong = {
                "version": "0.2.2",
                "platform": other,
                "artifact": update_names(other)[0],
                "size": size + 1,
                "sha256": "0" * 64,
            }
            for field, value in wrong.items():
                with self.subTest(platform=platform, field=field):
                    folder = self.release()
                    manifest = folder / manifest_name
                    content = json.loads(manifest.read_text(encoding="utf-8"))
                    content[field] = value
                    manifest.write_text(json.dumps(content), encoding="utf-8")
                    self.resign(manifest)
                    result = self.check(folder)
                    self.assert_failure(
                        result, f"FAIL {platform}:", f"{manifest_name} has {field} {json.dumps(value)}, expected")
                    # Only the wrong field is reported, so the new signature is good.
                    self.assertEqual(len(self.failures(result)), 1, result.stdout)

    def test_optional_platform_absent_passes(self):
        result = self.check(self.release())
        self.assert_status(result, 0)
        self.assertIn(f"SKIP {OPTIONAL}:", result.stdout)

    def test_optional_platform_with_one_file_fails(self):
        for present in update_names(OPTIONAL):
            with self.subTest(present=present):
                folder = self.release()
                shutil.copyfile(self.signed / present, folder / present)
                self.assert_missing(
                    self.check(folder), *(name for name in update_names(OPTIONAL) if name != present))

    def test_optional_platform_complete_passes(self):
        result = self.check(self.release(*REQUIRED, OPTIONAL))
        self.assert_status(result, 0)
        self.assertIn(f"OK   {OPTIONAL}:", result.stdout)

    @unittest.skipUnless(os.name == "posix", "the fake openssl command needs a POSIX system")
    def test_openssl_without_ed25519_support_exits_2(self):
        # macOS ships a LibreSSL as /usr/bin/openssl that has no -rawin option.
        folder = self.release()
        fake = temporary_folder(self)
        openssl = fake / "openssl"
        openssl.write_text("#!/bin/sh\necho \"unknown option '-rawin'\" >&2\nexit 1\n", encoding="utf-8")
        openssl.chmod(0o755)
        env = dict(os.environ)
        env["PATH"] = str(fake) + os.pathsep + env.get("PATH", "")
        result = run_tool(VERSION, "--dir", folder, "--public-key", self.public_key_file, env=env)
        self.assert_status(result, 2)
        self.assertIn("OpenSSL 3 or newer", result.stderr)
        self.assertNotIn("PASSED", result.stdout)

    def test_check_that_cannot_run_exits_2(self):
        folder = self.release()
        bad_key = temporary_folder(self) / "bad.hex"
        bad_key.write_text("not a key\n", encoding="utf-8")
        cases = {
            "no such folder": self.check(folder / "absent"),
            "bad public key": self.check(folder, key=bad_key),
            "no such public key": self.check(folder, key=folder / "absent.hex"),
            "bad version": self.check(folder, "0.2"),
            "no source": run_tool(VERSION),
        }
        for label, result in cases.items():
            with self.subTest(label):
                self.assert_status(result, 2)
                self.assertNotIn("PASSED", result.stdout)


FAKE_GH = """
import json, sys
from pathlib import Path

here = Path(__file__).resolve().parent
arguments = sys.argv[1:]
with (here / "calls.jsonl").open("a", encoding="utf-8") as log:
    log.write(json.dumps(arguments) + "\\n")
releases = json.loads((here / "releases.json").read_text(encoding="utf-8"))
if "--jq" in arguments:
    query = arguments[arguments.index("--jq") + 1]
    for release in releases:
        if '"%s"' % release["tag_name"] in query:
            print(json.dumps(release))
else:
    number = arguments[-1].rsplit("/", 1)[1]
    sys.stdout.buffer.write((here / "assets" / number).read_bytes())
"""


@unittest.skipUnless(os.name == "posix", "the fake gh command needs a POSIX system")
class FakeGitHubTests(ToolAssertions):
    """--github against a stand-in gh on PATH. Nothing reaches the network."""

    @classmethod
    def setUpClass(cls):
        root = temporary_folder(cls)
        private_key, cls.public_key_file = generate_key(root, "release")
        cls.signed = root / "signed"
        cls.signed.mkdir()
        for platform in REQUIRED:
            sign(private_key, platform, VERSION, write_payload(cls.signed, platform))

    def check_github(self, tag, names):
        fake = temporary_folder(self)
        (fake / "assets").mkdir()
        assets = []
        for number, name in enumerate(names, start=1):
            shutil.copyfile(self.signed / name, fake / "assets" / str(number))
            assets.append({"id": number, "name": name, "state": "uploaded",
                           "size": (self.signed / name).stat().st_size})
        releases = [{"tag_name": tag, "draft": True, "assets": assets}]
        (fake / "releases.json").write_text(json.dumps(releases), encoding="utf-8")
        gh = fake / "gh"
        gh.write_text(f"#!{sys.executable}\n{FAKE_GH}", encoding="utf-8")
        gh.chmod(0o755)

        env = dict(os.environ)
        env["PATH"] = str(fake) + os.pathsep + env.get("PATH", "")
        # If the real gh were ever reached, it would find no credentials.
        for variable in ("GH_TOKEN", "GITHUB_TOKEN"):
            env.pop(variable, None)
        env["GH_CONFIG_DIR"] = str(fake / "gh-config")
        result = run_tool(VERSION, "--github", "--public-key", self.public_key_file, env=env)

        calls = [json.loads(line) for line in (fake / "calls.jsonl").read_text(encoding="utf-8").splitlines()]
        self.assertTrue(calls, "the fake gh was not called")
        for call in calls:
            self.assertEqual(call[:3], ["api", "--method", "GET"], call)
            self.assertEqual(call.count("--method"), 1, call)
            self.assertFalse(set(call) & set(FORBIDDEN_GH_FLAGS), call)
        return result

    def test_complete_draft_passes(self):
        result = self.check_github(f"v{VERSION}", REQUIRED_NAMES)
        self.assert_status(result, 0)
        self.assertIn("draft", result.stdout)
        self.assertIn("PASSED", result.stdout)

    def test_release_not_found_fails(self):
        result = self.check_github("v0.2.2", REQUIRED_NAMES)
        self.assert_failure(result, f"FAIL release: no release or draft tagged v{VERSION}")

    def test_draft_with_missing_files_fails(self):
        missing = update_names("macos-arm64")
        result = self.check_github(f"v{VERSION}", update_names("windows-x64"))
        self.assert_missing(result, *missing)


REAL_ASSETS = os.environ.get("BACKTRACKING_RELEASE_ASSETS")


@unittest.skipUnless(REAL_ASSETS, "BACKTRACKING_RELEASE_ASSETS is not set")
class RealReleaseTests(ToolAssertions):
    """The real v0.2.3 transition builds, checked and damaged only as temporary copies."""

    @classmethod
    def setUpClass(cls):
        root = temporary_folder(cls)
        cls.copy = root / "assets"
        # copyfile leaves read-only permissions behind, so the copy can be changed.
        shutil.copytree(REAL_ASSETS, cls.copy, copy_function=shutil.copyfile)
        cls.new_key_file = Path(os.environ["BACKTRACKING_NEW_PUBLIC_KEY"])
        cls.old_key_file = Path(os.environ["BACKTRACKING_OLD_PUBLIC_KEY"])

    def release(self):
        folder = temporary_folder(self) / "assets"
        shutil.copytree(self.copy, folder)
        return folder

    def check(self, folder, key=None):
        return run_tool(VERSION, "--dir", folder, "--public-key", key or self.new_key_file)

    def test_new_public_key_passes(self):
        result = self.check(self.release())
        self.assert_status(result, 0)
        for platform in REQUIRED:
            self.assertIn(f"OK   {platform}:", result.stdout)

    def test_old_public_key_fails(self):
        result = self.check(self.release(), self.old_key_file)
        for platform in REQUIRED:
            _, manifest, signature = update_names(platform)
            self.assert_failure(result, f"FAIL {platform}: {signature} does not verify {manifest}")

    def test_each_missing_update_file_fails(self):
        for name in REQUIRED_NAMES:
            with self.subTest(name=name):
                folder = self.release()
                (folder / name).unlink()
                self.assert_missing(self.check(folder), name)

    def test_each_corrupted_update_file_fails(self):
        for platform in REQUIRED:
            for name in update_names(platform):
                with self.subTest(name=name):
                    folder = self.release()
                    flip_byte(folder / name)
                    self.assert_corruption_reported(self.check(folder), platform, name)


if __name__ == "__main__":
    unittest.main()
