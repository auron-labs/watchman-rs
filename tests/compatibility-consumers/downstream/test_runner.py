#!/usr/bin/env python3
"""Tests for the downstream harness: run.py classification, the Boat runner lifecycle, and the summary."""

import importlib.util
import json
import os
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
SCRIPT = ROOT / "scripts/run-downstream-boat.py"
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(ROOT / "scripts"))
import contract
import run

spec = importlib.util.spec_from_file_location("boat_runner", SCRIPT)
assert spec is not None and spec.loader is not None
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)

FAKE = """#!/usr/bin/env python3
import json, os, pathlib, sys, time
sys.path.insert(0, os.environ['DOWNSTREAM_DIR'])
import contract
args=sys.argv[2:]
with open(os.environ['FAKE_LOG'],'a') as f: f.write(json.dumps(args)+'\\n')
mode=os.environ['FAKE_MODE']
if args[0]=='new':
    print('[]', flush=True)
    print(json.dumps({'event':'created','id':'bx_owned'}), flush=True)
    if mode=='create-failure': sys.exit(1)
    print(json.dumps({'event':'ready','id':'bx_owned'}), flush=True)
elif args[0]=='ssh':
    remote=sys.stdin.read()
    pathlib.Path(os.environ['FAKE_REMOTE']).write_text(remote)
    command=next(line for line in remote.splitlines() if 'run-downstream-boat-remote.sh' in line)
    pathlib.Path(os.environ['FAKE_PROJECTS']).write_text(json.dumps(command.split()[3:]))
    if mode=='interrupt': time.sleep(60)
    if mode=='remote-failure': sys.exit(1)
elif args[:2]==['scp','--recursive']:
    if mode=='download-failure': sys.exit(1)
    output=pathlib.Path(args[-1]); output.mkdir()
    projects=json.loads(pathlib.Path(os.environ['FAKE_PROJECTS']).read_text())
    rows=[{'project':p,'lane':lane,'control':control,'status':'pass'}
          for p, lane, control in contract.cases(projects)]
    if mode=='missing-new-project-case':
        rows=[row for row in rows if not (row['project']=='buck2' and row['lane']=='rust' and row['control']=='positive')]
    if mode=='incomplete': rows=[]
    parity=[{'project':project,'baseline':'original','status':'pass',
             'scenarios_compared':len(contract.SCENARIOS[project])} for project in projects]
    if mode=='missing-parity': parity=[]
    if mode=='missing-new-project-comparison':
        parity=[row for row in parity if row['project']!='buck2']
    if mode=='parity-failure': parity[0]['status']='compatibility failure'
    (output/'summary.json').write_text(json.dumps({'results':rows,'parity':parity}))
elif args[0]=='delete' and mode=='cleanup-failure': sys.exit(1)
"""

OUTAGE_LOG = """throw er; // Unhandled 'error' event
    at WatchmanWatcher.emitError (/work/node_modules/metro-file-map/src/watchers/AbstractWatcher.js:75:19)
"""


class MetroOutageClassificationTests(unittest.TestCase):
    def test_socket_loss_after_a_restart_is_an_outage(self):
        for code in ("ENOENT", "ECONNREFUSED", "ECONNRESET"):
            with self.subTest(code=code):
                error = {"connection_error_code": code}
                self.assertEqual(run.metro_restart_outage_errors([{"command": ["clock"]}, error], OUTAGE_LOG), [error])

    def test_other_failures_stay_failures(self):
        reset = [{"connection_error_code": "ECONNRESET"}]
        for description, rows, log in [
            ("non-Watchman crash", reset, OUTAGE_LOG.replace("WatchmanWatcher", "OtherWatcher")),
            ("handled error", reset, OUTAGE_LOG.replace("Unhandled 'error' event", "handled error")),
            ("unrelated socket failure", [{"connection_error_code": "EPIPE"}], OUTAGE_LOG),
        ]:
            with self.subTest(description):
                self.assertEqual(run.metro_restart_outage_errors(rows, log), [])


class NegativeControlTests(unittest.TestCase):
    def test_a_connection_error_row_is_a_rejection(self):
        with self.assertRaises(run.BackendFailure):
            run.reject_unreachable_daemon([{"command": ["clock"]}, {"connection_error_code": "ENOENT"}])

    def test_a_crash_without_connection_error_is_not_a_rejection(self):
        for rows in ([], [{"connection_error_code": "EPIPE"}]):
            with self.subTest(rows=rows), self.assertRaises(RuntimeError) as raised:
                run.reject_unreachable_daemon(rows)
            self.assertNotIsInstance(raised.exception, run.BackendFailure)


class SubscriptionReadyTests(unittest.TestCase):
    def test_dependency_subscription_and_unacknowledged_subscribe_are_not_readiness(self):
        with tempfile.TemporaryDirectory(prefix="test-downstream-trace-") as directory:
            trace = Path(directory) / "trace.jsonl"
            with patch.object(run, "TRACE", trace):
                trace.write_text(json.dumps({"response": {"subscribe": "files:/opt/suite"}}) + "\n")
                self.assertFalse(run.subscription_ready("files:/work/project"))
                with trace.open("a") as output:
                    output.write(json.dumps({"command": ["subscribe", "/work/project", "files:/work/project"]}) + "\n")
                self.assertFalse(run.subscription_ready("files:/work/project"))
                with trace.open("a") as output:
                    output.write(json.dumps({"response": {"subscribe": "files:/work/project"}}) + "\n")
                self.assertTrue(run.subscription_ready("files:/work/project"))


class ContractTests(unittest.TestCase):
    def test_metro_compares_against_the_modern_original(self):
        self.assertEqual(
            contract.cases(["metro"]),
            [
                ("metro", "original_modern", "positive"),
                ("metro", "original_modern", "negative"),
                ("metro", "rust", "positive"),
                ("metro", "rust", "negative"),
            ],
        )
        self.assertEqual({lane for _, lane, _ in contract.cases(["git"])}, {"original", "rust"})

    def test_result_names_split_from_the_right(self):
        self.assertEqual(
            contract.parse_result_name("watchman-make-rust-positive"), ("watchman-make", "rust", "positive")
        )
        with self.assertRaises(ValueError):
            contract.parse_result_name("malformed")


class BoatRunnerTests(unittest.TestCase):
    projects = ("unison", "watchman-make", "buck2")

    def run_mode(self, work, mode):
        log = work / (mode + ".jsonl")
        env = dict(
            os.environ,
            PATH=str(work) + ":" + os.environ["PATH"],
            FAKE_LOG=str(log),
            FAKE_MODE=mode,
            DOWNSTREAM_DIR=str(HERE),
            FAKE_REMOTE=str(work / (mode + ".remote")),
            FAKE_PROJECTS=str(work / (mode + ".projects")),
        )
        args = [sys.executable, str(SCRIPT), "--projects", *self.projects, "--output", str(work / mode)]
        with (work / (mode + ".log")).open("w") as output:
            process = subprocess.Popen(args, env=env, stdout=output, stderr=subprocess.STDOUT)
            if mode == "interrupt":
                deadline = time.monotonic() + 10
                while not log.exists() or '"ssh"' not in log.read_text():
                    self.assertLess(time.monotonic(), deadline, "Runner never started remote work")
                    time.sleep(0.05)
                process.send_signal(signal.SIGTERM)
            code = process.wait(timeout=20)
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        return code, (work / (mode + ".log")).read_text(), calls

    def test_lifecycle_modes(self):
        expected_exit = {"success": 0, "interrupt": 130}
        modes = (
            "success",
            "create-failure",
            "remote-failure",
            "download-failure",
            "cleanup-failure",
            "incomplete",
            "missing-parity",
            "parity-failure",
            "missing-new-project-case",
            "missing-new-project-comparison",
            "interrupt",
        )
        with tempfile.TemporaryDirectory(prefix="test-downstream-boat-") as temporary:
            work = Path(temporary)
            fake = work / "boat"
            fake.write_text(FAKE)
            fake.chmod(0o700)
            for mode in modes:
                with self.subTest(mode=mode):
                    code, output, calls = self.run_mode(work, mode)
                    self.assertEqual(code, expected_exit.get(mode, 1))
                    if mode == "missing-new-project-case":
                        self.assertIn("Downloaded summary is incomplete", output)
                    if mode == "missing-new-project-comparison":
                        self.assertIn("lacks complete application parity comparisons", output)
                    self.assertEqual(calls[0], ["new", "--no-env", "--no-snapshots", "--ttl", "7200", "--json"])
                    self.assertEqual(calls[-1], ["delete", "bx_owned", "--yes"])
                    self.assertTrue(any(c[:2] == ["scp", "--recursive"] for c in calls))
                    self.assertFalse(any("current" in c for c in calls))
                    if mode not in {"create-failure", "interrupt"}:
                        remote_projects = json.loads((work / (mode + ".projects")).read_text())
                        self.assertEqual(remote_projects, list(self.projects))

    def test_success_report_and_input_archive(self):
        with tempfile.TemporaryDirectory(prefix="test-downstream-boat-") as temporary:
            work = Path(temporary)
            fake = work / "boat"
            fake.write_text(FAKE)
            fake.chmod(0o700)
            self.assertEqual(self.run_mode(work, "success")[0], 0)
            report = json.loads((work / "success/results/summary.json").read_text())
            self.assertEqual(
                {(r["project"], r["lane"], r["control"]) for r in report["results"]},
                {
                    (project, lane, control)
                    for project in self.projects
                    for lane in ("original", "rust")
                    for control in ("positive", "negative")
                },
            )
            with tarfile.open(work / "success/inputs.tar.gz") as archive:
                names = archive.getnames()
            self.assertIn("watchman-downstream/Cargo.lock", names)
            self.assertIn("watchman-downstream/tests/compatibility-consumers/downstream/run.py", names)
            self.assertFalse(
                any(set(Path(n).parts) & {".git", ".aws", ".codex", "node_modules", "target"} for n in names), names
            )
            source = json.loads((work / "success/source.json").read_text())
            self.assertTrue(source["files"]["Cargo.lock"])

    def test_input_allowlist_rejects_directory_symlinks(self):
        with tempfile.TemporaryDirectory(prefix="test-downstream-boat-") as temporary:
            work = Path(temporary)
            linked_root = work / "linked-source"
            linked_root.mkdir()
            (linked_root / "crates").symlink_to(work, target_is_directory=True)
            with self.assertRaisesRegex(ValueError, "refusing source symlink"):
                runner.bundle(work, linked_root)


if __name__ == "__main__":
    unittest.main()
