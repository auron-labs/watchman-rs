#!/usr/bin/env python3
"""Runnable lifecycle check: python3 tests/compatibility-consumers/downstream/test_runner.py."""

import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tarfile
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "scripts/run-downstream-boat.py"
spec = importlib.util.spec_from_file_location("runner", SCRIPT)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)
suite_spec = importlib.util.spec_from_file_location("suite", Path(__file__).with_name("run.py"))
suite = importlib.util.module_from_spec(suite_spec)
suite_spec.loader.exec_module(suite)

FAKE = '''#!/usr/bin/env python3
import json, os, pathlib, sys, time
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
    scenarios=json.loads(os.environ['FAKE_SCENARIOS'])
    rows=[{'project':project,'lane':lane,'control':control,'status':'pass'}
          for project in projects for lane in ['original','rust'] for control in ['positive','negative']]
    if mode=='missing-new-project-case':
        rows=[row for row in rows if not (row['project']=='buck2' and row['lane']=='rust' and row['control']=='positive')]
    if mode=='incomplete': rows=[]
    scenario_counts={project:len(scenarios[project]) for project in projects}
    parity=[{'project':project,'baseline':'original','status':'pass',
             'scenarios_compared':scenario_counts[project]} for project in projects]
    if mode=='missing-parity': parity=[]
    if mode=='missing-new-project-comparison':
        parity=[row for row in parity if row['project']!='buck2']
    if mode=='parity-failure': parity[0]['status']='compatibility failure'
    (output/'summary.json').write_text(json.dumps({'results':rows,'parity':parity}))
elif args[0]=='delete' and mode=='cleanup-failure': sys.exit(1)
'''


def check_metro_restart_outage_classification():
    outage_log = """throw er; // Unhandled 'error' event
    at WatchmanWatcher.emitError (/work/node_modules/metro-file-map/src/watchers/AbstractWatcher.js:75:19)
"""
    reset = {"connection_error": "Error: read ECONNRESET", "connection_error_code": "ECONNRESET"}
    before_restart_reset = {"connection_error_code": "ECONNRESET"}
    cursor = 1
    trace = [before_restart_reset, reset]
    assert suite.metro_restart_outage_errors(1, cursor, False, trace, outage_log) == [reset]
    assert not suite.metro_restart_outage_errors(1, cursor, False, [before_restart_reset], outage_log), \
        "A reset before the requested restart must not trigger recovery"

    for code in ("ENOENT", "ECONNREFUSED"):
        error = {"connection_error_code": code}
        assert suite.metro_restart_outage_errors(1, cursor, False, [{"command": ["clock"]}, error], outage_log) == [error]

    assert not suite.metro_restart_outage_errors(1, None, False, trace, outage_log), \
        "An outage without a requested daemon restart must remain a failure"
    assert not suite.metro_restart_outage_errors(1, cursor, True, trace, outage_log), \
        "A failure in the recovery application must not trigger recovery again"
    assert not suite.metro_restart_outage_errors(0, cursor, False, trace, outage_log), \
        "A successful application exit is not an outage"
    assert not suite.metro_restart_outage_errors(
        1, cursor, False, trace, outage_log.replace("WatchmanWatcher", "OtherWatcher")), \
        "A non-Watchman crash must remain a failure"
    assert not suite.metro_restart_outage_errors(
        1, cursor, False, trace, outage_log.replace("Unhandled 'error' event", "handled error")), \
        "A handled error must not trigger recovery"
    assert not suite.metro_restart_outage_errors(
        1, cursor, False, [{"command": ["clock"]}, {"connection_error_code": "EPIPE"}], outage_log), \
        "An unrelated socket failure must remain a failure"


def check_result_name_parsing():
    assert suite.parse_result_name("watchman-make-rust-positive") == (
        "watchman-make", "rust", "positive")
    try:
        suite.parse_result_name("malformed")
    except ValueError:
        pass
    else:
        raise AssertionError("Malformed downstream result names must be rejected")


check_metro_restart_outage_classification()
check_result_name_parsing()


with tempfile.TemporaryDirectory(prefix="test-downstream-boat-") as temporary:
    work = Path(temporary)
    trace = work / "trace.jsonl"
    old_trace = os.environ.get("WM_TRACE")
    os.environ["WM_TRACE"] = str(trace)
    try:
        # Django subscribes to imported dependencies before its project files.
        trace.write_text(json.dumps({"response": {"subscribe": "files:/opt/suite"}}) + "\n")
        assert not suite.subscription_ready("files:/work/project"), "Dependency subscription is not project readiness"
        with trace.open("a") as output:
            output.write(json.dumps({"command": ["subscribe", "/work/project", "files:/work/project"]}) + "\n")
        assert not suite.subscription_ready("files:/work/project"), "Subscribe must be acknowledged"
        with trace.open("a") as output:
            output.write(json.dumps({"response": {"subscribe": "files:/work/project"}}) + "\n")
        assert suite.subscription_ready("files:/work/project")
    finally:
        if old_trace is None:
            os.environ.pop("WM_TRACE")
        else:
            os.environ["WM_TRACE"] = old_trace
    fake = work / "boat"
    fake.write_text(FAKE)
    fake.chmod(0o700)
    projects = ("unison", "watchman-make", "buck2")
    for mode in ("success", "create-failure", "remote-failure", "download-failure",
                 "cleanup-failure", "incomplete", "missing-parity", "parity-failure",
                 "missing-new-project-case", "missing-new-project-comparison", "interrupt"):
        log = work / (mode + ".jsonl")
        env = dict(os.environ, PATH=str(work) + ":" + os.environ["PATH"],
                   FAKE_LOG=str(log), FAKE_MODE=mode,
                   FAKE_REMOTE=str(work / (mode + ".remote")),
                   FAKE_PROJECTS=str(work / (mode + ".projects")),
                   FAKE_SCENARIOS=json.dumps(suite.SCENARIOS))
        args = [sys.executable, str(SCRIPT), "--projects", *projects,
                "--output", str(work / mode)]
        with (work / (mode + ".log")).open("w") as output:
            process = subprocess.Popen(args, env=env, stdout=output, stderr=subprocess.STDOUT)
            if mode == "interrupt":
                deadline = time.monotonic() + 10
                while not log.exists() or '"ssh"' not in log.read_text():
                    assert time.monotonic() < deadline, "Runner never started remote work"
                    time.sleep(0.05)
                process.send_signal(signal.SIGTERM)
            code = process.wait(timeout=20)
        assert code == (0 if mode == "success" else 130 if mode == "interrupt" else 1), (mode, code)
        output_text = (work / (mode + ".log")).read_text()
        if mode == "missing-new-project-case":
            assert "Downloaded summary is incomplete" in output_text
        if mode == "missing-new-project-comparison":
            assert "lacks complete application parity comparisons" in output_text
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        assert calls[0] == ["new", "--no-env", "--no-snapshots", "--ttl", "7200", "--json"]
        assert calls[-1] == ["delete", "bx_owned", "--yes"], calls
        assert any(c[:2] == ["scp", "--recursive"] for c in calls), calls
        assert not any("current" in c for c in calls)
        if mode not in {"create-failure", "interrupt"}:
            remote_projects = json.loads((work / (mode + ".projects")).read_text())
            assert remote_projects == list(projects), remote_projects
            assert all(project in runner.PROJECTS for project in projects)
        if mode == "success":
            report = json.loads((work / mode / "results/summary.json").read_text())
            assert {(row["project"], row["lane"], row["control"]) for row in report["results"]} == {
                (project, lane, control) for project in projects for lane in ("original", "rust")
                for control in ("positive", "negative")}
            assert {row["project"] for row in report["parity"]} == set(projects)
            assert {row["project"]: row["scenarios_compared"] for row in report["parity"]} == {
                project: len(suite.SCENARIOS[project]) for project in projects}
        with tarfile.open(work / mode / "inputs.tar.gz") as archive:
            names = archive.getnames()
            assert "watchman-downstream/Cargo.lock" in names
            assert "watchman-downstream/tests/compatibility-consumers/downstream/run.py" in names
            assert not any(set(Path(n).parts) & {".git", ".aws", ".codex", "node_modules", "target"}
                           for n in names), names
        source = json.loads((work / mode / "source.json").read_text())
        assert source["files"]["Cargo.lock"]
    help_result = subprocess.run([sys.executable, SCRIPT, "--help"], env=env, capture_output=True)
    assert help_result.returncode == 0
    linked_root = work / "linked-source"
    linked_root.mkdir()
    (linked_root / "crates").symlink_to(work, target_is_directory=True)
    runner.ROOT = linked_root
    try:
        runner.bundle(work)
    except ValueError as error:
        assert "refusing source symlink" in str(error)
    else:
        raise AssertionError("Input allowlist followed a directory symlink")
print("Metro outage classification and Boat runner lifecycle, interruption, and archive checks passed")
