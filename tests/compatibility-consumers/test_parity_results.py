#!/usr/bin/env python3
"""Negative controls for the parity gate's libtest result adapter."""

import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("parity_results", ROOT / "scripts/check-parity-results.py")
parity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(parity)


class ParityResultTests(unittest.TestCase):
    required = ["cpp_and_rust_first", "cpp_and_rust_second"]
    log = (
        "running 3 tests\n"
        "test compatibility_profile_gate ... ok\n"
        "test cpp_and_rust_first ... ok\n"
        "test cpp_and_rust_second ... ok\n\n"
        "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 20 filtered out; finished in 1s\n"
    )

    def test_complete_run_and_nocapture_diagnostics(self):
        for log in [self.log, self.log.replace(
            "test cpp_and_rust_first ... ok",
            "test cpp_and_rust_first ... diagnostic\nmore diagnostic\nok",
        )]:
            results, errors = parity.check_results(self.required, log, 0)
            self.assertEqual(errors, [])
            self.assertEqual(results, dict.fromkeys(self.required, "ok"))

    def test_rejects_missing_duplicate_undeclared_failed_or_skipped_results(self):
        for log in [
            "", self.log.replace("test cpp_and_rust_first ... ok\n", ""),
            self.log.replace("test cpp_and_rust_first ... ok", "test cpp_and_rust_first ... ignored, reason"),
            self.log.replace("test cpp_and_rust_first ... ok", "test cpp_and_rust_first ... FAILED"),
            self.log + "test cpp_and_rust_first ... ok\n",
            self.log + "test cpp_and_rust_extra ... ok\n",
            self.log + "PARITY_SKIP: unavailable prerequisite\n",
            self.log.replace("test compatibility_profile_gate ... ok\n", ""),
            self.log.replace("3 passed", "0 passed"),
            self.log.replace("0 ignored", "1 ignored"),
            self.log.replace("test result: ok.", "test result: FAILED."),
            self.log + "test result: ok. 0 passed; 0 failed; 0 ignored;\n",
        ]:
            with self.subTest(log=log):
                self.assertTrue(parity.check_results(self.required, log, 0)[1])

    def test_successful_output_cannot_override_a_failed_command(self):
        self.assertTrue(parity.check_results(self.required, self.log, 101)[1])

    def test_empty_or_duplicate_requirements_fail(self):
        for required in [[], [self.required[0], self.required[0]]]:
            self.assertTrue(parity.check_results(required, self.log, 0)[1])

    def test_unrun_is_distinct_from_failed(self):
        results, _ = parity.check_results(self.required, "test cpp_and_rust_first ... FAILED\n", 101)
        self.assertEqual(results, {self.required[0]: "FAILED", self.required[1]: "UNRUN"})

    def test_fingerprints_include_dirty_and_untracked_inputs(self):
        with tempfile.TemporaryDirectory(prefix="wm-fingerprint-") as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "--quiet", str(root)], check=True)
            (root / "crates").mkdir()
            tracked = root / "crates/tracked.rs"
            tracked.write_text("original")
            subprocess.run(["git", "add", "crates/tracked.rs"], cwd=root, check=True)
            before = parity.input_fingerprints(root)
            tracked.write_text("modified")
            (root / "crates/new.rs").write_text("new")
            after = parity.input_fingerprints(root)
            self.assertNotEqual(before["crates/tracked.rs"], after["crates/tracked.rs"])
            self.assertIn("crates/new.rs", after)

    def test_cli_retains_failed_and_unrun_cases_with_input_identities(self):
        with tempfile.TemporaryDirectory(prefix="wm-report-") as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "--quiet", str(root)], check=True)
            (root / "docs").mkdir()
            (root / "docs/compatibility-profile.json").write_text(json.dumps({
                "test_configuration": {"required_scenarios": self.required},
                "modern_oracle": {"source_revision": "test-source-pin"},
            }))
            log = root / "failed.log"
            log.write_text("test cpp_and_rust_first ... FAILED\n")
            oracle = root / "oracle"
            oracle.write_bytes(b"test oracle identity")
            rust = root / "rust"
            rust.write_bytes(b"test target identity")
            args = ["check-parity-results.py", str(log), "--status", "101",
                    "--target", "modern", "--oracle", str(oracle), "--rust-bin", str(rust),
                    "--command", "cargo", "test", "--locked"]
            original = subprocess.check_output

            def output(command, **kwargs):
                if command == ["rustc", "--version"]:
                    return "test compiler\n"
                return original(command, **kwargs)

            with patch.object(parity, "ROOT", root), patch.object(sys, "argv", args), \
                    patch.object(parity.subprocess, "check_output", side_effect=output), \
                    patch.dict(parity.os.environ, {"WATCHMAN_ORACLE_RECEIPT": ""}):
                self.assertEqual(parity.main(), 1)
            report = json.loads(Path(str(log) + ".json").read_text())
            self.assertEqual(report["results"], {self.required[0]: "FAILED", self.required[1]: "UNRUN"})
            self.assertEqual(report["binaries"]["rust"]["sha256"], parity.sha256(rust))
            self.assertEqual(report["log"]["sha256"], parity.sha256(log))
            self.assertEqual(report["command"], ["cargo", "test", "--locked"])
            self.assertIn("docs/compatibility-profile.json", report["inputs"])


if __name__ == "__main__":
    unittest.main()
