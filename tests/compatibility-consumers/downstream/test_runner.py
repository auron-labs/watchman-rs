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
    if mode=='interrupt': time.sleep(60)
    if mode=='remote-failure': sys.exit(1)
elif args[:2]==['scp','--recursive']:
    if mode=='download-failure': sys.exit(1)
    output=pathlib.Path(args[-1]); output.mkdir()
    rows=[{'project':'git','lane':lane,'control':control,'status':'pass'}
          for lane in ['original','rust'] for control in ['positive','negative']]
    if mode=='incomplete': rows=[]
    (output/'summary.json').write_text(json.dumps({'results':rows}))
elif args[0]=='delete' and mode=='cleanup-failure': sys.exit(1)
'''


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
    for mode in ("success", "create-failure", "remote-failure", "download-failure",
                 "cleanup-failure", "incomplete", "interrupt"):
        log = work / (mode + ".jsonl")
        env = dict(os.environ, PATH=str(work) + ":" + os.environ["PATH"],
                   FAKE_LOG=str(log), FAKE_MODE=mode)
        args = [sys.executable, str(SCRIPT), "--projects", "git", "--output", str(work / mode)]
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
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        assert calls[0] == ["new", "--no-env", "--no-snapshots", "--ttl", "7200", "--json"]
        assert calls[-1] == ["delete", "bx_owned", "--yes"], calls
        assert any(c[:2] == ["scp", "--recursive"] for c in calls), calls
        assert not any("current" in c for c in calls)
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
print("Boat runner lifecycle, interruption, and archive checks passed")
