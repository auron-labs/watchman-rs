#!/usr/bin/env python3
"""Run with python3 tests/compatibility-consumers/test_modern_oracle.py."""

import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import os
import platform
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/modern-watchman-oracle.py"
sys.path.insert(0, str(ROOT / "scripts"))
spec = importlib.util.spec_from_file_location("modern_oracle", SCRIPT)
assert spec is not None and spec.loader is not None
oracle = importlib.util.module_from_spec(spec)
spec.loader.exec_module(oracle)

GIT_IDENTITY = ["-c", "user.name=Oracle Test", "-c", "user.email=oracle@example.invalid", "-c", "commit.gpgsign=false"]
FAKE_GETDEPS = """import json, os, sys
from pathlib import Path
args = sys.argv[1:]
def option(name):
    return args[args.index(name) + 1]
Path(os.environ["FAKE_GETDEPS_LOG"]).write_text(json.dumps({
    "args": args, "env": {k: v for k, v in os.environ.items() if k in ("WATCHMAN_VERSION_OVERRIDE", "FBSOURCE_DATE")}}))
build, install = Path(option("--build-dir")), Path(option("--install-dir"))
build.mkdir()
defines = json.loads(option("--extra-cmake-defines"))
(build / "CMakeCache.txt").write_text("".join(f"{k}:STRING={v}\\n" for k, v in defines.items())
                                       + f"CMAKE_HOME_DIRECTORY:INTERNAL={option('--src-dir')}\\n")
(install / "bin").mkdir(parents=True)
binary = install / "bin/watchman"
binary.write_text("#!/bin/sh\\nprintf '%s\\\\n' VERSION\\n")
binary.chmod(0o755)
"""


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def run_git(cwd, *args):
    return subprocess.check_output(["git", *args], cwd=cwd, text=True).strip()


def commit_fixture(source, files):
    for name, content in files.items():
        path = source / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        run_git(source, "add", name)
    run_git(source, *GIT_IDENTITY, "commit", "--quiet", "-m", "fixture")


class OracleTestCase(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="wm-oracle-test-")
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name).resolve()
        self.data, modern_target = oracle.profile()
        self.modern = copy.deepcopy(modern_target)
        self.legacy = copy.deepcopy(self.data["macos_oracle"])

    def make_source(self, repository):
        source = self.base / "source"
        source.mkdir()
        run_git(source, "init", "--quiet")
        run_git(source, "remote", "add", "origin", repository)
        commit_fixture(source, {"source.txt": "upstream fixture\n"})
        return source

    def write_binary(self, name, version):
        binary = self.base / name
        binary.write_text(f"#!/bin/sh\nprintf '%s\\n' '{version}'\n")
        binary.chmod(0o755)
        return binary


class ModernOracleTests(OracleTestCase):
    def setUp(self):
        super().setUp()
        self.source = self.make_source(self.modern["repository"])
        self.modern["source_revision"] = run_git(self.source, "rev-parse", "HEAD")
        self.binary = self.write_binary("watchman", self.modern["version"])
        self.cache = self.base / "CMakeCache.txt"
        self.cache.write_text(
            "".join(f"{key}:STRING={value}\n" for key, value in self.modern["cmake_defines"].items())
            + f"CMAKE_HOME_DIRECTORY:INTERNAL={self.source}\n"
        )
        self.identity = {
            "repository": self.modern["repository"],
            "revision": self.modern["source_revision"],
            "source_dir": str(self.source),
            "cache": str(self.cache),
            "cache_sha256": digest(self.cache),
            "oracle": str(self.binary),
            "version": self.modern["version"],
            "sha256": digest(self.binary),
            "host": {
                "os": {"Linux": "linux", "Darwin": "macos"}[platform.system()],
                "architecture": platform.machine(),
            },
        }
        self.receipt = self.base / "receipt.json"
        self.receipt.write_text(json.dumps(self.identity))
        self.env = {
            "WATCHMAN_CPP_BIN": str(self.binary),
            "WATCHMAN_ORACLE_SOURCE_DIR": str(self.source),
            "WATCHMAN_ORACLE_RECEIPT": str(self.receipt),
        }

    def check(self):
        return oracle.check(self.data, self.modern, self.env)

    def test_matching_source_build_is_accepted(self):
        self.assertEqual(self.check(), digest(self.binary))

    def test_profile_rejects_incomplete_pins_or_build_controls(self):
        for field, value in [
            ("source_revision", "main"),
            ("version", ""),
            ("cmake_defines", {"CMAKE_BUILD_TYPE": "Release"}),
        ]:
            with self.subTest(field=field):
                data = copy.deepcopy(self.data)
                data["modern_oracle"][field] = value
                path = self.base / "invalid-profile.json"
                path.write_text(json.dumps(data))
                with self.assertRaises(ValueError):
                    oracle.profile(path)

    def test_installer_runs_the_declared_macos_build_command(self):
        oracle.check_installer(self.data)
        data = copy.deepcopy(self.data)
        data["macos_oracle"]["build_command"] += " --with-something-else"
        with self.assertRaisesRegex(ValueError, "build_command"):
            oracle.check_installer(data)

    def test_rejects_missing_or_relative_inputs(self):
        for name in self.env:
            with self.subTest(name=name):
                original = self.env[name]
                self.env[name] = ""
                with self.assertRaisesRegex(ValueError, name):
                    self.check()
                self.env[name] = "relative"
                with self.assertRaisesRegex(ValueError, "absolute"):
                    self.check()
                self.env[name] = original

    def test_rejects_wrong_source_revision_and_dirty_checkout(self):
        self.modern["source_revision"] = "0" * 40
        with self.assertRaisesRegex(ValueError, "revision mismatch"):
            self.check()
        self.modern["source_revision"] = run_git(self.source, "rev-parse", "HEAD")
        (self.source / "source.txt").write_text("modified\n")
        with self.assertRaisesRegex(ValueError, "dirty"):
            self.check()
        run_git(self.source, "checkout", "--", "source.txt")
        (self.source / "untracked").touch()
        with self.assertRaisesRegex(ValueError, "dirty"):
            self.check()

    def test_rejects_wrong_source_repository(self):
        run_git(self.source, "remote", "set-url", "origin", "https://example.invalid/watchman.git")
        with self.assertRaisesRegex(ValueError, "origin"):
            self.check()

    def test_rejects_modified_binary_before_executing_it(self):
        marker = self.base / "executed"
        self.binary.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
        with self.assertRaisesRegex(ValueError, "digest"):
            self.check()
        self.assertFalse(marker.exists())

    def test_rejects_wrong_version_even_with_matching_digest(self):
        self.binary.write_text("#!/bin/sh\necho 4.9.0\n")
        self.receipt.write_text(json.dumps(dict(self.identity, sha256=digest(self.binary))))
        with self.assertRaisesRegex(ValueError, "version mismatch"):
            self.check()

    def test_rejects_different_build_flags_or_source_directory(self):
        original = self.cache.read_text()
        self.cache.write_text(original.replace("ENABLE_EDEN_SUPPORT:STRING=OFF", "ENABLE_EDEN_SUPPORT:STRING=ON"))
        with self.assertRaisesRegex(ValueError, "ENABLE_EDEN_SUPPORT"):
            self.check()
        self.cache.write_text(original.replace(str(self.source), str(self.base)))
        with self.assertRaisesRegex(ValueError, "different source"):
            self.check()

    def test_rejects_altered_receipt(self):
        for field, value in [
            ("sha256", "0" * 64),
            ("revision", "0" * 40),
            ("cache_sha256", "0" * 64),
            ("oracle", "/wrong/watchman"),
            ("host", {"os": "macos", "architecture": "wrong"}),
        ]:
            with self.subTest(field=field):
                self.receipt.write_text(json.dumps(dict(self.identity, **{field: value})))
                with self.assertRaises(ValueError):
                    self.check()

    def test_rejects_a_host_outside_the_profile(self):
        self.data["supported_hosts"] = []
        with self.assertRaisesRegex(ValueError, "unsupported parity host"):
            self.check()

    def test_build_refuses_an_existing_prefix(self):
        with self.assertRaises(FileExistsError):
            oracle.build(self.base, self.data, self.modern)

    def test_build_from_a_fixture_origin_records_a_checkable_receipt(self):
        origin = self.base / "origin"
        origin.mkdir()
        run_git(origin, "init", "--quiet")
        commit_fixture(
            origin, {"build/fbcode_builder/getdeps.py": FAKE_GETDEPS.replace("VERSION", self.modern["version"])}
        )
        target = dict(self.modern, repository=str(origin), source_revision=run_git(origin, "rev-parse", "HEAD"))
        prefix = self.base / "private build"
        getdeps_log = self.base / "getdeps.json"
        with (
            patch.dict(
                os.environ,
                {"WATCHMAN_VERSION_OVERRIDE": "wrong", "FBSOURCE_DATE": "wrong", "FAKE_GETDEPS_LOG": str(getdeps_log)},
            ),
            contextlib.redirect_stdout(io.StringIO()) as printed,
        ):
            oracle.build(prefix, self.data, target)
        recorded = json.loads(getdeps_log.read_text())
        self.assertEqual(recorded["env"], {})
        self.assertNotIn("--allow-system-packages", recorded["args"])
        self.assertIn(f"WATCHMAN_CPP_BIN={prefix / 'install/bin/watchman'}", printed.getvalue())
        env = {
            "WATCHMAN_CPP_BIN": str(prefix / "install/bin/watchman"),
            "WATCHMAN_ORACLE_SOURCE_DIR": str(prefix / "source"),
            "WATCHMAN_ORACLE_RECEIPT": str(prefix / "watchman-oracle-receipt.json"),
        }
        self.assertEqual(oracle.check(self.data, target, env), digest(prefix / "install/bin/watchman"))

    def test_cli_requires_the_oracle_environment(self):
        result = subprocess.run(
            ["python3", str(SCRIPT), "check"],
            env={"PATH": "/usr/bin:/bin"},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("WATCHMAN_CPP_BIN", result.stderr)
        self.assertEqual(result.stdout, "")


class LegacyOracleTests(OracleTestCase):
    def setUp(self):
        super().setUp()
        self.source = self.make_source(self.legacy["repository"])
        self.legacy["source_revision"] = run_git(self.source, "rev-parse", "HEAD")
        self.data["macos_oracle"] = self.legacy
        self.prefix = self.base / "prefix"
        (self.prefix / "bin").mkdir(parents=True)
        self.binary = self.prefix / "bin/watchman"
        self.binary.write_text("#!/bin/sh\necho 4.9.0\n")
        self.binary.chmod(0o755)
        with contextlib.redirect_stdout(io.StringIO()) as printed:
            oracle.record_legacy(self.prefix, self.source, self.data)
        self.printed = printed.getvalue()
        self.env = {
            "WATCHMAN_CPP_BIN": str(self.binary),
            "WATCHMAN_ORACLE_SOURCE_DIR": str(self.source),
            "WATCHMAN_ORACLE_RECEIPT": str(self.prefix / "watchman-oracle-receipt.json"),
        }

    def test_recorded_receipt_is_accepted_and_environment_is_printed(self):
        self.assertEqual(oracle.check(self.data, self.data["macos_oracle"], self.env, legacy=True), digest(self.binary))
        for name, value in self.env.items():
            self.assertIn(f"{name}={value}", self.printed)

    def test_rejects_modified_binary_before_executing_it(self):
        marker = self.base / "executed"
        self.binary.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
        with self.assertRaisesRegex(ValueError, "digest"):
            oracle.check(self.data, self.data["macos_oracle"], self.env, legacy=True)
        self.assertFalse(marker.exists())

    def test_rejects_dirty_source_and_wrong_version(self):
        (self.source / "untracked").touch()
        with self.assertRaisesRegex(ValueError, "dirty"):
            oracle.check(self.data, self.data["macos_oracle"], self.env, legacy=True)
        (self.source / "untracked").unlink()
        self.binary.write_text("#!/bin/sh\necho 20261017.093359.0\n")
        receipt = self.prefix / "watchman-oracle-receipt.json"
        receipt.write_text(json.dumps(dict(json.loads(receipt.read_text()), sha256=digest(self.binary))))
        with self.assertRaisesRegex(ValueError, "version mismatch"):
            oracle.check(self.data, self.data["macos_oracle"], self.env, legacy=True)


if __name__ == "__main__":
    unittest.main()
