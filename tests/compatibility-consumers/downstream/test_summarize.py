#!/usr/bin/env python3
"""Tests for collecting container results and comparing Rust with the original daemon."""

import base64
import io
import json
import sys
import tempfile
import unittest
import unittest.mock
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import summarize

SCENARIOS = {"cold": "a", "warm": "b"}


class SummarizeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="wm-summarize-")
        self.addCleanup(self.temp.cleanup)
        self.results = Path(self.temp.name)
        patcher = unittest.mock.patch.dict(summarize.SCENARIOS, {"git": list(SCENARIOS)})
        patcher.start()
        self.addCleanup(patcher.stop)

    def write_case(self, lane, control="positive", status="pass", exit_code=0, scenarios=None, result=True, **extra):
        stem = f"git-{lane}-{control}"
        (self.results / f"{stem}.exit").write_text(f"{exit_code}\n")
        (self.results / f"{stem}.log").write_text("")
        if result:
            (self.results / stem).mkdir()
            row = {
                "project": "git",
                "lane": lane,
                "control": control,
                "status": status,
                "scenarios": SCENARIOS if scenarios is None else scenarios,
                **extra,
            }
            (self.results / stem / "result.json").write_text(json.dumps(row))

    def parity(self):
        return summarize.summarize(self.results)["parity"]

    def test_matching_scenarios_pass(self):
        self.write_case("original")
        self.write_case("rust")
        self.assertEqual(
            self.parity(), [{"project": "git", "baseline": "original", "status": "pass", "scenarios_compared": 2}]
        )

    def test_divergence_names_the_first_scenario_and_fails_the_rust_row(self):
        self.write_case("original")
        self.write_case("rust", scenarios={"cold": "a", "warm": "different"})
        report = summarize.summarize(self.results)
        self.assertEqual(report["parity"][0]["status"], "compatibility failure")
        self.assertEqual(report["parity"][0]["first_divergent_scenario"], "warm")
        rust = next(r for r in report["results"] if r["lane"] == "rust")
        self.assertEqual(
            (rust["status"], rust["error"]), ("compatibility failure", "Application output differs at warm")
        )

    def test_failing_original_turns_rust_compatibility_failure_into_baseline_failure(self):
        self.write_case("original", status="baseline failure", error="original broke")
        self.write_case("rust", status="compatibility failure", error="rust broke")
        report = summarize.summarize(self.results)
        rust = next(r for r in report["results"] if r["lane"] == "rust")
        self.assertEqual((rust["status"], rust["baseline_error"]), ("baseline failure", "original broke"))
        self.assertEqual(report["parity"][0]["status"], "baseline failure")

    def test_nonzero_exit_or_missing_result_is_a_setup_failure(self):
        self.write_case("original", exit_code=3)
        self.write_case("rust", result=False)
        rows = {r["lane"]: r for r in summarize.summarize(self.results)["results"]}
        self.assertEqual(rows["original"]["status"], "setup failure")
        self.assertEqual(rows["rust"]["status"], "setup failure")
        self.assertIn("No result", rows["rust"]["error"])

    def test_artifact_entries_cannot_escape_the_result_directory(self):
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w") as output:
            output.writestr("../escape.txt", "x")
        log = "WM_ARTIFACTS " + base64.b64encode(archive.getvalue()).decode()
        with self.assertRaisesRegex(ValueError, "Invalid artifact entry"):
            summarize.extract_artifacts(log, self.results / "out")
        self.assertFalse((self.results / "escape.txt").exists())

    def test_artifacts_are_unpacked_next_to_their_log(self):
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w") as output:
            output.writestr("result.json", "{}")
        log = "noise\nWM_ARTIFACTS " + base64.b64encode(archive.getvalue()).decode()
        summarize.extract_artifacts(log, self.results / "out")
        self.assertEqual((self.results / "out/result.json").read_text(), "{}")


if __name__ == "__main__":
    unittest.main()
