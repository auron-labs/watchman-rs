#!/usr/bin/env python3
"""Run with python3 tests/compatibility-consumers/test_modern_oracle.py."""

import copy
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/modern-watchman-oracle.py"
spec = importlib.util.spec_from_file_location("modern_oracle", SCRIPT)
oracle = importlib.util.module_from_spec(spec)
spec.loader.exec_module(oracle)


class ModernOracleTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="wm-oracle-test-")
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name).resolve()
        self.source = self.base / "source"
        self.source.mkdir()
        self.git("init", "--quiet")
        self.git("remote", "add", "origin", "https://github.com/facebook/watchman.git")
        (self.source / "source.txt").write_text("upstream fixture\n")
        self.git("add", "source.txt")
        self.git("-c", "user.name=Oracle Test", "-c", "user.email=oracle@example.invalid",
                 "-c", "commit.gpgsign=false", "commit", "--quiet", "-m", "fixture")
        self.data, self.target = oracle.profile()
        self.target = copy.deepcopy(self.target)
        self.target["source_revision"] = self.git("rev-parse", "HEAD")
        self.binary = self.base / "watchman"
        self.binary.write_text(f"#!/bin/sh\nprintf '%s\\n' '{self.target['version']}'\n")
        self.binary.chmod(0o755)
        self.cache = self.base / "CMakeCache.txt"
        self.cache.write_text("\n".join(
            f"{key}:STRING={value}" for key, value in self.target["cmake_defines"].items()
        ) + f"\nCMAKE_HOME_DIRECTORY:INTERNAL={self.source}\n")
        self.receipt = self.base / "receipt.json"
        self.identity = oracle.build_identity(self.source, self.cache, self.binary,
                                              self.data, self.target)
        self.receipt.write_text(json.dumps(self.identity))
        self.env = {"WATCHMAN_CPP_BIN": str(self.binary),
                    "WATCHMAN_ORACLE_SOURCE_DIR": str(self.source),
                    "WATCHMAN_ORACLE_RECEIPT": str(self.receipt)}

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.source, text=True).strip()

    def check(self):
        return oracle.check(self.data, self.target, self.env)

    def test_matching_source_build_is_accepted(self):
        self.assertEqual(self.check(), oracle.sha256(self.binary))

    def test_profile_rejects_incomplete_pins_or_build_controls(self):
        for field, value in [("source_revision", "main"), ("version", ""),
                             ("cmake_defines", {"CMAKE_BUILD_TYPE": "Release"})]:
            with self.subTest(field=field):
                data = copy.deepcopy(self.data)
                data["modern_oracle"][field] = value
                path = self.base / "invalid-profile.json"
                path.write_text(json.dumps(data))
                with patch.object(oracle, "PROFILE", path), self.assertRaises(ValueError):
                    oracle.profile()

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
        self.target["source_revision"] = "0" * 40
        with self.assertRaisesRegex(ValueError, "revision mismatch"):
            self.check()
        self.target["source_revision"] = self.git("rev-parse", "HEAD")
        (self.source / "source.txt").write_text("modified\n")
        with self.assertRaisesRegex(ValueError, "dirty"):
            self.check()
        self.git("checkout", "--", "source.txt")
        (self.source / "untracked").touch()
        with self.assertRaisesRegex(ValueError, "dirty"):
            self.check()

    def test_rejects_wrong_source_repository(self):
        self.git("remote", "set-url", "origin", "https://example.invalid/watchman.git")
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
        self.identity["sha256"] = oracle.sha256(self.binary)
        self.receipt.write_text(json.dumps(self.identity))
        with self.assertRaisesRegex(ValueError, "version mismatch"):
            self.check()

    def test_rejects_different_build_flags_or_source_directory(self):
        original = self.cache.read_text()
        self.cache.write_text(original.replace("ENABLE_EDEN_SUPPORT:STRING=OFF",
                                               "ENABLE_EDEN_SUPPORT:STRING=ON"))
        with self.assertRaisesRegex(ValueError, "ENABLE_EDEN_SUPPORT"):
            self.check()
        self.cache.write_text(original.replace(str(self.source), str(self.base)))
        with self.assertRaisesRegex(ValueError, "different source"):
            self.check()

    def test_rejects_altered_receipt_and_foreign_host(self):
        for field, value in [("sha256", "0" * 64), ("revision", "0" * 40),
                             ("cache_sha256", "0" * 64), ("oracle", "/wrong/watchman"),
                             ("host", {"os": "macos", "architecture": "wrong"})]:
            with self.subTest(field=field):
                receipt = dict(self.identity, **{field: value})
                self.receipt.write_text(json.dumps(receipt))
                with self.assertRaises(ValueError):
                    self.check()

    def test_unsupported_host_and_existing_build_prefix_fail(self):
        with patch.object(oracle.platform, "machine", return_value="unsupported"):
            with self.assertRaisesRegex(ValueError, "unsupported parity host"):
                self.check()
        with self.assertRaises(FileExistsError):
            oracle.build(self.base, self.data, self.target)

    def test_builder_records_a_checkable_receipt_without_global_installation(self):
        prefix = self.base / "private build"
        calls = []

        def run(args, **kwargs):
            calls.append(args)
            if args[:2] == ["git", "fetch"]:
                shutil.copytree(self.source, prefix / "source", dirs_exist_ok=True)
            elif args[:2] == ["git", "checkout"]:
                pass
            elif "getdeps.py" in args[1]:
                self.assertNotIn("--allow-system-packages", args)
                self.assertNotIn("WATCHMAN_VERSION_OVERRIDE", kwargs["env"])
                self.assertNotIn("FBSOURCE_DATE", kwargs["env"])
                cache = prefix / "build/CMakeCache.txt"
                cache.parent.mkdir()
                cache.write_text(self.cache.read_text().replace(str(self.source), str(prefix / "source")))
                binary = prefix / "install/bin/watchman"
                binary.parent.mkdir(parents=True)
                shutil.copy2(self.binary, binary)
            else:
                return subprocess.run(args, **kwargs)
            return subprocess.CompletedProcess(args, 0)

        processes = SimpleNamespace(run=run, check_output=subprocess.check_output)
        with patch.object(oracle, "subprocess", processes), patch.dict(
            os.environ, {"WATCHMAN_VERSION_OVERRIDE": "wrong", "FBSOURCE_DATE": "wrong"}
        ):
            oracle.build(prefix, self.data, self.target)
        fetch = next(args for args in calls if args[:2] == ["git", "fetch"])
        self.assertEqual(fetch[-1], self.target["source_revision"])
        self.env = {"WATCHMAN_CPP_BIN": str(prefix / "install/bin/watchman"),
                    "WATCHMAN_ORACLE_SOURCE_DIR": str(prefix / "source"),
                    "WATCHMAN_ORACLE_RECEIPT": str(prefix / "watchman-oracle-receipt.json")}
        self.assertEqual(self.check(), oracle.sha256(self.binary))

    def test_cli_errors_and_help(self):
        help_result = subprocess.run(["python3", str(SCRIPT), "--help"], capture_output=True, text=True)
        self.assertEqual(help_result.returncode, 0)
        self.assertIn("build", help_result.stdout)
        result = subprocess.run(["python3", str(SCRIPT), "check"], env={"PATH": "/usr/bin:/bin"},
                                capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("WATCHMAN_CPP_BIN", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_parity_wrapper_rejects_unknown_target_before_running_cargo(self):
        result = subprocess.run(["bash", str(ROOT / "scripts/run-compatibility-parity.sh")],
                                env={"PATH": "/usr/bin:/bin", "WATCHMAN_CPP_BIN": str(self.binary),
                                     "WATCHMAN_PARITY_TARGET": "typo"},
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("modern or legacy", result.stderr)


if __name__ == "__main__":
    unittest.main()
