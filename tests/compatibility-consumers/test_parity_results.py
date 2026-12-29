#!/usr/bin/env python3
"""Negative controls for the parity gate's libtest result adapter."""

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import ClassVar

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/check-parity-results.py"
sys.path.insert(0, str(ROOT / "scripts"))
spec = importlib.util.spec_from_file_location("parity_results", SCRIPT)
assert spec is not None and spec.loader is not None
parity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(parity)


class ParityResultTests(unittest.TestCase):
    required: ClassVar[list[str]] = ["cpp_and_rust_first", "cpp_and_rust_second"]
    gate = "compatibility_profile_gate"
    log = (
        "running 3 tests\n"
        "test compatibility_profile_gate ... ok\n"
        "test cpp_and_rust_first ... ok\n"
        "test cpp_and_rust_second ... ok\n\n"
        "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 20 filtered out; finished in 1s\n"
    )

    def test_complete_run_and_nocapture_diagnostics(self):
        for log in [
            self.log,
            self.log.replace(
                "test cpp_and_rust_first ... ok",
                "test cpp_and_rust_first ... diagnostic\nmore diagnostic\nok",
            ),
        ]:
            results, errors = parity.check_results(self.required, self.gate, log, 0)
            self.assertEqual(errors, [])
            self.assertEqual(results, dict.fromkeys(self.required, "ok"))

    def test_each_defect_is_reported_by_its_own_check(self):
        first = "cpp_and_rust_first"
        for description, log, expected in [
            ("empty log", "", ["cpp_and_rust_first: UNRUN", "oracle validation gate did not pass"]),
            ("missing result", self.log.replace("test cpp_and_rust_first ... ok\n", ""), ["cpp_and_rust_first: UNRUN"]),
            (
                "ignored result",
                self.log.replace("test cpp_and_rust_first ... ok", "test cpp_and_rust_first ... ignored, reason"),
                ["cpp_and_rust_first: ignored"],
            ),
            (
                "failed result",
                self.log.replace("test cpp_and_rust_first ... ok", "test cpp_and_rust_first ... FAILED"),
                ["cpp_and_rust_first: FAILED"],
            ),
            ("duplicate result", self.log + "test cpp_and_rust_first ... ok\n", [f"duplicate result: {first}"]),
            (
                "undeclared scenario",
                self.log + "test cpp_and_rust_extra ... ok\n",
                ["undeclared scenario: cpp_and_rust_extra"],
            ),
            ("skip marker", self.log + "PARITY_SKIP: unavailable prerequisite\n", ["unapproved PARITY_SKIP marker"]),
            (
                "missing gate",
                self.log.replace("test compatibility_profile_gate ... ok\n", ""),
                ["oracle validation gate did not pass"],
            ),
            (
                "summary count",
                self.log.replace("3 passed", "0 passed"),
                ["libtest summary does not establish a complete successful run"],
            ),
            (
                "ignored summary",
                self.log.replace("0 ignored", "1 ignored"),
                ["libtest summary does not establish a complete successful run"],
            ),
            (
                "failed summary",
                self.log.replace("test result: ok.", "test result: FAILED."),
                ["libtest summary does not establish a complete successful run"],
            ),
            (
                "second summary",
                self.log + "test result: ok. 0 passed; 0 failed; 0 ignored;\n",
                ["expected exactly one libtest summary"],
            ),
        ]:
            with self.subTest(description):
                errors = parity.check_results(self.required, self.gate, log, 0)[1]
                for message in expected:
                    self.assertIn(message, errors)

    def test_successful_output_cannot_override_a_failed_command(self):
        self.assertEqual(parity.check_results(self.required, self.gate, self.log, 101)[1], ["test command exited 101"])

    def test_empty_or_duplicate_requirements_fail(self):
        for required, log in [
            ([], "test compatibility_profile_gate ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;\n"),
            (
                [self.required[0]] * 2,
                self.log.replace("test cpp_and_rust_second ... ok\n", "").replace("3 passed", "2 passed"),
            ),
        ]:
            with self.subTest(required=required):
                self.assertIn(
                    "required scenarios must be nonempty and unique",
                    parity.check_results(required, self.gate, log, 0)[1],
                )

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
            (root / "docs/compatibility-profile.json").write_text(
                json.dumps(
                    {
                        "test_configuration": {"required_scenarios": self.required, "gate_test": self.gate},
                        "modern_oracle": {"source_revision": "test-source-pin"},
                    }
                )
            )
            log = root / "failed.log"
            log.write_text("test cpp_and_rust_first ... FAILED\n")
            oracle = root / "oracle"
            oracle.write_bytes(b"test oracle identity")
            rust = root / "rust"
            rust.write_bytes(b"test target identity")
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    str(log),
                    "--root",
                    str(root),
                    "--status",
                    "101",
                    "--target",
                    "modern",
                    "--oracle",
                    str(oracle),
                    "--rust-bin",
                    str(rust),
                    "--rustc",
                    "rustc 1.100.0 (test)",
                    "--command",
                    "cargo",
                    "test",
                    "--locked",
                    "--",
                    "--ignored",
                ],
                env={**os.environ, "WATCHMAN_ORACLE_RECEIPT": ""},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            report = json.loads(Path(str(log) + ".json").read_text())
            self.assertEqual(report["results"], {self.required[0]: "FAILED", self.required[1]: "UNRUN"})
            self.assertEqual(report["binaries"]["rust"]["sha256"], hashlib.sha256(b"test target identity").hexdigest())
            self.assertEqual(
                report["binaries"]["oracle"]["sha256"], hashlib.sha256(b"test oracle identity").hexdigest()
            )
            self.assertEqual(report["log"]["sha256"], hashlib.sha256(log.read_bytes()).hexdigest())
            self.assertEqual(report["environment"]["rustc"], "rustc 1.100.0 (test)")
            self.assertEqual(report["command"], ["cargo", "test", "--locked", "--", "--ignored"])
            self.assertIn("docs/compatibility-profile.json", report["inputs"])


class ParityWrapperTests(unittest.TestCase):
    def test_rejects_unknown_target_before_running_cargo(self):
        result = subprocess.run(
            ["bash", str(ROOT / "scripts/run-compatibility-parity.sh")],
            env={"PATH": "/usr/bin:/bin", "WATCHMAN_CPP_BIN": "/usr/bin/true", "WATCHMAN_PARITY_TARGET": "typo"},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("modern or legacy", result.stderr)


if __name__ == "__main__":
    unittest.main()
