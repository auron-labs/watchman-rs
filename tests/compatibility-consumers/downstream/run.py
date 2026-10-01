#!/usr/bin/env python3
"""One real application/daemon smoke test; invoked in a fresh container."""

import base64
import io
import json
import os
from pathlib import Path
import signal
import shutil
import subprocess
import sys
import time
import traceback
import urllib.error
import urllib.request
import zipfile

SUITE = Path(__file__).resolve().parent
WORK = Path("/work")
RESULTS = WORK / "results"
CHILDREN = []


class BackendFailure(RuntimeError):
    pass


def run(args, cwd=None):
    result = subprocess.run([str(a) for a in args], cwd=cwd, env=os.environ,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=30)
    with (RESULTS / "commands.log").open("ab") as log:
        log.write((repr([str(a) for a in args]) + "\n").encode() + result.stderr + result.stdout + b"\n")
    if result.returncode:
        if args[0] == "node" and any(json.loads(line).get("connection_error")
                                    for line in Path(os.environ["WM_TRACE"]).read_text().splitlines()):
            raise BackendFailure("Node application's Watchman connection failed; see trace.jsonl")
        raise RuntimeError(f"Command failed ({result.returncode}): {args}; {result.stderr.decode(errors='replace')}")
    return result.stdout


def start(args, log, cwd=None):
    with (RESULTS / log).open("wb") as output:
        process = subprocess.Popen([str(a) for a in args], cwd=cwd, env=os.environ,
                                   stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
    CHILDREN.append(process)
    return process


def wait_for(check, description, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.1)
    raise RuntimeError("Timed out: " + description)


def cli(*args):
    response = json.loads(run([os.environ["WM_BIN"], "--no-spawn", "--no-local",
        "--sockname=" + os.environ["WATCHMAN_SOCK"], "--statefile=/work/runtime/daemon/state",
        "--pidfile=/work/runtime/pid", "--logfile=/work/results/watchman.log",
        "--no-save-state", "--output-encoding=json", *args]))
    if "error" in response:
        raise RuntimeError(response["error"])
    return response


def preflight():
    import pywatchman
    root = WORK / "probe"
    root.mkdir()
    (root / ".watchmanconfig").write_text("{}")
    client = pywatchman.client(sockpath=os.environ["WATCHMAN_SOCK"], timeout=5)
    try:
        client.query("watch-project", str(root))
        clock = client.query("clock", str(root))["clock"]
        client.query("subscribe", str(root), "probe", {
            "since": clock, "fields": ["name"], "expression": ["type", "f"]})
        (root / "changed.txt").write_text("change")
        delivered = False
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and not delivered:
            event = client.receive()
            delivered = event.get("subscription") == "probe" and "changed.txt" in event.get("files", [])
        if not delivered:
            raise RuntimeError("Subscription preflight received no file change")
        (RESULTS / "preflight.json").write_text(json.dumps(event) + "\n")
    finally:
        client.close()


def evidence(required, live=False, incremental=False):
    rows = [json.loads(line) for line in Path(os.environ["WM_TRACE"]).read_text().splitlines()]
    successful = [r for r in rows if r.get("command") and not r.get("error")
                  and not (isinstance(r.get("response"), dict) and r["response"].get("error"))
                  and r.get("exit_code", 0) == 0 and "response" in r]
    seen = {r["command"][0] for r in successful}
    if not set(required) <= seen:
        raise BackendFailure(f"Missing successful Watchman calls: {set(required) - seen}; observed {seen}")
    if live and not any(isinstance(r.get("received"), dict)
                        and r["received"].get("subscription") and r["received"].get("files") for r in rows):
        raise BackendFailure("No application subscription delivered files")
    if incremental and not any(r["command"][0] == "query" and len(r["command"]) > 2
                              and isinstance(r["command"][2], dict) and r["command"][2].get("since")
                              for r in successful):
        raise BackendFailure("No application query with a since cursor")


def git(root):
    run(["git", "init", "-q"], root)
    run(["git", "config", "user.email", "test@example.invalid"], root)
    run(["git", "config", "user.name", "sandbox"], root)
    (root / "tracked.txt").write_text("initial\n")
    (root / ".gitignore").write_text("ignored*\n")
    run(["git", "add", "."], root)
    run(["git", "commit", "-qm", "initial"], root)
    run(["git", "config", "core.fsmonitor", SUITE / "fsmonitor-watchman"], root)
    run(["git", "config", "core.fsmonitorHookVersion", "2"], root)
    run(["git", "config", "core.untrackedCache", "true"], root)

    def status():
        monitored = run(["git", "status", "--porcelain=v1", "-z", "-uall"], root)
        scanned = run(["git", "-c", "core.fsmonitor=false", "status", "--porcelain=v1", "-z", "-uall"], root)
        if monitored != scanned:
            raise RuntimeError(f"Git fsmonitor status differs from scan: {monitored!r} != {scanned!r}")
    status()
    status()
    (root / "tracked.txt").write_text("modified\n")
    (root / "new file.txt").write_text("new\n")
    (root / "ignored.txt").write_text("ignored\n")
    status()
    (root / "new file.txt").rename(root / "renamed file.txt")
    (root / "tracked.txt").unlink()
    status()
    evidence(["query", "watch", "clock"], incremental=True)


def jest(root):
    executable = SUITE / "node_modules/jest/bin/jest.js"
    (root / "jest.config.json").write_text(json.dumps({"rootDir": str(root),
        "testMatch": ["**/*.test.js"], "cacheDirectory": str(WORK / "cache")}))
    (root / "value.js").write_text("module.exports = 1;\n")
    (root / "one.test.js").write_text("test('value', () => expect(require('./value')).toBe(1));\n")
    args = ["node", executable, "--config", root / "jest.config.json", "--watchman=true"]

    def listing(expected):
        found = {Path(p).name for p in json.loads(run([*args, "--listTests", "--json", "--maxWorkers=1"], root))}
        if found != expected:
            raise RuntimeError(f"Jest discovered {found}, expected {expected}")
    listing({"one.test.js"})
    run([*args, "--runInBand"], root)
    listing({"one.test.js"})
    (root / "two.test.js").write_text("test('two', () => expect(2).toBe(2));\n")
    listing({"one.test.js", "two.test.js"})
    (root / "one.test.js").rename(root / "renamed.test.js")
    (root / "two.test.js").unlink()
    listing({"renamed.test.js"})
    (root / "value.js").write_text("module.exports = 2;\n")
    (root / "renamed.test.js").write_text("test('value', () => expect(require('./value')).toBe(2));\n")
    run([*args, "--runInBand"], root)
    evidence(["watch-project", "query"], incremental=True)


def subscription_ready(name):
    return any(json.loads(line).get("response", {}).get("subscribe") == name
               for line in Path(os.environ["WM_TRACE"]).read_text().splitlines())


def django(root):
    (root / "sitecustomize.py").write_text(
        f"import sys\nsys.path.insert(0, {str(SUITE)!r})\nimport trace_clients, pywatchman\ntrace_clients.observe(pywatchman)\n")
    (root / "settings.py").write_text(
        "SECRET_KEY='sandbox'\nDEBUG=True\nALLOWED_HOSTS=['127.0.0.1']\nROOT_URLCONF='urls'\n"
        "LOGGING={'version':1,'disable_existing_loggers':False,'handlers':{'console':{'class':'logging.StreamHandler'}},"
        "'loggers':{'django.utils.autoreload':{'handlers':['console'],'level':'DEBUG'}}}\n")
    (root / "urls.py").write_text("from django.urls import path\nfrom views import view\nurlpatterns=[path('',view)]\n")
    view = root / "views.py"
    def source(value):
        return "import os\nfrom django.http import HttpResponse\ndef view(request):\n    return HttpResponse('" + value + ":'+str(os.getpid()))\n"
    view.write_text(source("before"))
    env_path = os.environ.get("PYTHONPATH", "")
    os.environ["PYTHONPATH"] = str(root)
    os.environ["DJANGO_SETTINGS_MODULE"] = "settings"
    process = start([sys.executable, "-m", "django", "runserver", "127.0.0.1:8000", "--nothreading"],
                    "django.log", root)
    def backend():
        log = (RESULTS / "django.log").read_text()
        if "StatReloader" in log:
            raise BackendFailure("Django selected StatReloader (version gate or unavailable Watchman)")
        if process.poll() is not None:
            raise RuntimeError("Django exited during startup; see django.log")
        return "WatchmanReloader" in log
    wait_for(backend, "Django WatchmanReloader")
    def response():
        try:
            with urllib.request.urlopen("http://127.0.0.1:8000/", timeout=1) as reply:
                return reply.read().decode()
        except (OSError, urllib.error.URLError):
            return None
    before = wait_for(response, "Django HTTP ready")
    if not before.startswith("before:"):
        raise RuntimeError(f"Unexpected Django response: {before}")
    # Subscribe must be established before the mutation, including module imports.
    wait_for(lambda: subscription_ready(f"files:{root}"), "Django subscribe")
    temporary = root / "views.py.new"
    temporary.write_text(source("after"))
    temporary.replace(view)
    def reloaded():
        after = response()
        return after if after and after.startswith("after:") and after.split(":")[1] != before.split(":")[1] else None
    after = wait_for(reloaded, "Django changed HTTP response and child PID")
    (RESULTS / "http.json").write_text(json.dumps({"before": before, "after": after}) + "\n")
    os.environ["PYTHONPATH"] = env_path
    evidence(["watch-project", "clock", "subscribe"], live=True)


def mercurial(root):
    run(["hg", "init"], root)
    config = root / ".hg/hgrc"
    config.write_text(f"[ui]\nusername = sandbox\n[extensions]\nfsmonitor =\ntrace = {SUITE / 'trace_clients.py'}\n"
                     f"[fsmonitor]\nwatchman_exe = {WORK / 'bin/watchman'}\nmode = paranoid\n")
    (root / "tracked.txt").write_text("initial\n")
    (root / ".hgignore").write_text("syntax: glob\nignored*\n")
    run(["hg", "add"], root)
    run(["hg", "commit", "-m", "initial"], root)

    def status():
        monitored = run(["hg", "--debug", "status", "-0"], root)
        # --debug also writes diagnostics to stdout: compare the plain status run.
        if b"fallback to core status" in monitored or b"Watchman unavailable" in monitored:
            raise BackendFailure("Mercurial fell back to core status")
        watched = run(["hg", "status", "-0"], root)
        scanned = run(["hg", "--config", "extensions.fsmonitor=!", "status", "-0"], root)
        if watched != scanned:
            raise RuntimeError(f"Mercurial fsmonitor status differs from scan: {watched!r} != {scanned!r}")
    status()
    (root / "tracked.txt").write_text("modified\n")
    (root / "new file.txt").write_text("new\n")
    (root / "ignored.txt").write_text("ignored\n")
    status()
    config.write_text(config.read_text().replace("mode = paranoid", "mode = on"))
    (root / "new file.txt").rename(root / "renamed file.txt")
    (root / "tracked.txt").unlink()
    status()
    run(["hg", "revert", "--all", "--no-backup"], root)
    (root / "tracked.txt").write_text("second\n")
    run(["hg", "commit", "-m", "second"], root)
    run(["hg", "update", "-r", "0"], root)
    status()
    evidence(["query", "clock", "state-enter", "state-leave"], incremental=True)


def main():
    project, lane, control = sys.argv[1:]
    if project not in {"git", "jest", "django", "metro", "mercurial"} or lane not in {"original", "original_modern", "rust"} or control not in {"positive", "negative"}:
        raise ValueError("Invalid project, daemon lane, or control")
    for name in ("home", "runtime", "bin", "cache", "results", "project"):
        (WORK / name).mkdir(mode=0o700, parents=True, exist_ok=True)
    os.environ["WM_BIN"] = f"/opt/{lane}/bin/watchman"
    os.environ["WATCHMAN_SOCK"] = str(WORK / "runtime/daemon/w.sock")
    # Rust creates and marks its own socket directory; precreating it would
    # intentionally trip its refusal to adopt an unmanaged directory.
    if lane.startswith("original"):
        (WORK / "runtime/daemon").mkdir(mode=0o700)
    os.environ["WATCHMAN_CONFIG_FILE"] = str(WORK / "watchman.json")
    os.environ["WM_TRACE"] = str(RESULTS / "trace.jsonl")
    os.environ["PATH"] = str(WORK / "bin") + ":" + os.environ["PATH"]
    os.environ["NODE_OPTIONS"] = "--require=" + str(SUITE / "node.cjs")
    os.environ["NODE_PATH"] = str(SUITE / "node_modules")
    os.environ["GIT_TRACE_FSMONITOR"] = str(RESULTS / "git-fsmonitor.log")
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
    (WORK / "watchman.json").write_text("{}")
    (WORK / "project/.watchmanconfig").write_text("{}")
    Path(os.environ["WM_TRACE"]).touch()
    wrapper = WORK / "bin/watchman"
    wrapper.write_text(f'#!/bin/sh\nexec /opt/venv/bin/python3 {SUITE / "trace_clients.py"} "$@"\n')
    wrapper.chmod(0o700)
    row = {"project": project, "lane": lane, "control": control, "status": "setup failure"}
    started = time.monotonic()
    try:
        if control == "negative" and Path(os.environ["WATCHMAN_SOCK"]).exists():
            raise RuntimeError("Negative control unexpectedly has a daemon socket")
        if control == "positive":
            daemon = start([os.environ["WM_BIN"], "--foreground", "--no-save-state",
                "--sockname=" + os.environ["WATCHMAN_SOCK"], "--pidfile=/work/runtime/pid",
                "--logfile=/work/results/watchman.log", "--statefile=/work/runtime/daemon/state"], "daemon.log")
            wait_for(lambda: Path(os.environ["WATCHMAN_SOCK"]).exists() or daemon.poll() is not None,
                     "daemon socket", 5)
            if daemon.poll() is not None:
                raise RuntimeError("Daemon exited during startup: " + (RESULTS / "daemon.log").read_text())
            if cli("get-sockname")["sockname"] != os.environ["WATCHMAN_SOCK"] or cli("get-pid")["pid"] != daemon.pid:
                raise RuntimeError("Unexpected daemon identity")
            preflight()
        row["status"] = "compatibility failure" if lane == "rust" else "baseline failure"
        try:
            if project == "metro":
                # Running the preload itself as main would reuse its cached
                # module and skip the fixture. It instruments clients directly.
                os.environ.pop("NODE_OPTIONS")
                # Metro's bootstrap module must be in a writable watched root
                # so original Watchman can create synchronization cookies.
                shutil.copytree(SUITE / "node_modules", WORK / "node_modules")
                shutil.copy2(SUITE / "node.cjs", WORK / "node.cjs")
                (WORK / "node_modules/metro-runtime/.watchmanconfig").write_text("{}")
                run(["node", WORK / "node.cjs", WORK / "project"])
                evidence(["watch-project", "subscribe"], live=True)
            else:
                globals()[project](WORK / "project")
        except BackendFailure as error:
            if control != "negative":
                raise
            row.update(status="pass", negative_rejection=str(error))
        else:
            if control == "negative":
                raise RuntimeError("Negative control accepted a run with no Watchman daemon")
            row["status"] = "pass"
    except Exception as error:
        if isinstance(error, (FileNotFoundError, subprocess.TimeoutExpired)):
            row["status"] = "setup failure"
        row["error"] = str(error)
        traceback.print_exc()
    finally:
        for process in reversed(CHILDREN):
            try:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=3)
            except ProcessLookupError:
                pass
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
        row["duration_seconds"] = round(time.monotonic() - started, 3)
        (RESULTS / "result.json").write_text(json.dumps(row, indent=2) + "\n")
        print(json.dumps(row), flush=True)
        # Docker drops tmpfs contents when a container exits. Export evidence
        # through stdout before exit, including unsuccessful application cases.
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as output:
            for path in sorted(RESULTS.iterdir()):
                if path.is_file() and not path.is_symlink():
                    output.write(path, path.name)
        print("WM_ARTIFACTS " + base64.b64encode(archive.getvalue()).decode(), flush=True)
    return int(row["status"] != "pass")


if __name__ == "__main__":
    sys.exit(main())
