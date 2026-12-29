#!/usr/bin/env python3
"""Real application parity scenarios; invoked in a fresh container per daemon."""

import argparse
import base64
import io
import json
import os
import shutil
import signal
import subprocess
import sys
import time
import traceback
import urllib.error
import urllib.request
import zipfile
from pathlib import Path
from typing import Any

from contract import (
    ARTIFACT_PREFIX,
    BUCK2_BINARY,
    CONTROLS,
    DAEMON_UNREACHABLE,
    LANES,
    PROJECTS,
    RESULT_FILE,
    RESULTS,
    RUST_UNISON_FSMONITOR,
    SCENARIO_FILE,
    SCENARIOS,
    TRACE,
    WORK,
    cli_argv,
    isolation_flags,
    lanes_for,
    read_rows,
    succeeded,
    watchman_bin,
)

SUITE = Path(__file__).resolve().parent
CHILDREN = []
# Child interpreters start with this to record every pywatchman call into the trace.
PYWATCHMAN_TRACE = (
    "import sys\n"
    f"sys.path.insert(0, {str(SUITE)!r})\n"
    "import pywatchman, trace_clients\n"
    "trace_clients.observe(pywatchman)\n"
)


def scenario(name, value):
    values = json.loads(SCENARIO_FILE.read_text()) if SCENARIO_FILE.exists() else {}
    if name in values:
        raise RuntimeError(f"Scenario executed twice: {name}")
    values[name] = value
    SCENARIO_FILE.write_text(json.dumps(values, indent=2) + "\n")


def trace_rows():
    return read_rows(TRACE)


def body_pid(body):
    """The serving process id a Django response body ends with ("<text>:<pid>")."""
    return body_pid(body)


def metro_restart_outage_errors(rows, log):
    """Connection failures after a requested daemon restart that explain Metro's native crash."""
    if "Unhandled 'error' event" not in log or "WatchmanWatcher" not in log:
        return []
    return [row for row in rows if row.get("connection_error_code") in DAEMON_UNREACHABLE | {"ECONNRESET"}]


class BackendFailure(RuntimeError):
    pass


def reject_unreachable_daemon(rows):
    """A negative control passes only when the client itself reported the missing daemon."""
    if not any(row.get("connection_error_code") in DAEMON_UNREACHABLE for row in rows):
        raise RuntimeError("Client exited without reporting that the Watchman daemon is unreachable")
    raise BackendFailure("Client could not reach the absent Watchman daemon")


def run(args, cwd=None, inspect=None):
    """Run a command, log it, and return stdout; `inspect` may raise BackendFailure first."""
    result = subprocess.run(
        [str(a) for a in args], cwd=cwd, env=os.environ, capture_output=True, timeout=30, check=False
    )
    with (RESULTS / "commands.log").open("ab") as log:
        log.write((repr([str(a) for a in args]) + "\n").encode() + result.stderr + result.stdout + b"\n")
    if inspect:
        inspect(result)
    if result.returncode:
        raise RuntimeError(f"Command failed ({result.returncode}): {args}; {result.stderr.decode(errors='replace')}")
    return result.stdout


def inspect_node(result):
    if b"retrying once with node crawler" in result.stderr.lower():
        raise BackendFailure("Jest fell back to its Node crawler; see commands.log")
    if result.returncode and any(row.get("connection_error") for row in trace_rows()):
        raise BackendFailure("Node application's Watchman connection failed; see trace.jsonl")


def inspect_hg(result):
    if any(
        b"fsmonitor" in line
        and any(message in line for message in (b"fallback", b"unavailable", b"mismatch", b"differ"))
        for line in (result.stderr + result.stdout).lower().splitlines()
    ):
        raise BackendFailure("Mercurial reported fsmonitor fallback or a scan mismatch; see commands.log")


def run_node(args, cwd=None):
    return run(args, cwd, inspect_node)


def run_hg(args, cwd=None):
    return run(args, cwd, inspect_hg)


def start(args, log, cwd=None, env=None):
    with (RESULTS / log).open("wb") as output:
        process = subprocess.Popen(
            [str(a) for a in args],
            cwd=cwd,
            env=os.environ if env is None else env,
            stdout=output,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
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
    response = json.loads(run([os.environ["WM_BIN"], *cli_argv(os.environ["WATCHMAN_SOCK"], *args)]))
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
        client.query("subscribe", str(root), "probe", {"since": clock, "fields": ["name"], "expression": ["type", "f"]})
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


def evidence(required, live=False, incremental=False, since=0):
    rows = trace_rows()[since:]
    successful = [r for r in rows if succeeded(r)]
    seen = {r["command"][0] for r in successful}
    if not set(required) <= seen:
        raise BackendFailure(f"Missing successful Watchman calls: {set(required) - seen}; observed {seen}")
    if live and not any(
        isinstance(r.get("received"), dict) and r["received"].get("subscription") and r["received"].get("files")
        for r in rows
    ):
        raise BackendFailure("No application subscription delivered files")
    if incremental and not any(
        r["command"][0] == "query"
        and len(r["command"]) > 2
        and isinstance(r["command"][2], dict)
        and r["command"][2].get("since")
        for r in successful
    ):
        raise BackendFailure("No application query with a since cursor")


def stop(process):
    """Terminate a child's whole process group, including members that outlive the leader."""
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        process.wait()


def start_daemon(log="daemon.log"):
    sockname = os.environ["WATCHMAN_SOCK"]
    daemon = start([os.environ["WM_BIN"], "--foreground", "--no-save-state", *isolation_flags(sockname)], log)
    wait_for(lambda: Path(sockname).exists() or daemon.poll() is not None, "daemon socket", 5)
    if daemon.poll() is not None:
        raise RuntimeError("Daemon exited during startup: " + (RESULTS / log).read_text())
    if cli("get-sockname")["sockname"] != sockname or cli("get-pid")["pid"] != daemon.pid:
        raise RuntimeError("Unexpected daemon identity")
    return daemon


class Daemon:
    """The positive-control daemon under test; negative controls run without one."""

    def __init__(self):
        self.process = start_daemon()

    def restart(self):
        stop(self.process)
        Path(os.environ["WATCHMAN_SOCK"]).unlink(missing_ok=True)
        self.process = start_daemon(f"daemon-restarted-{len(CHILDREN)}.log")


def git(root, control, daemon):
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

    def status(name):
        cursor = len(trace_rows())
        monitored = run(["git", "status", "--porcelain=v1", "-z", "-uall"], root)
        scanned = run(["git", "-c", "core.fsmonitor=false", "status", "--porcelain=v1", "-z", "-uall"], root)
        if monitored != scanned:
            raise RuntimeError(f"Git fsmonitor status differs from scan: {monitored!r} != {scanned!r}")
        evidence(["query"], since=cursor)
        scenario(name, monitored.hex())

    status("cold")
    status("warm")
    (root / "tracked.txt").write_text("modified\n")
    (root / "new file.txt").write_text("new\n")
    (root / "ignored.txt").write_text("ignored\n")
    status("edit-create-ignore")
    (root / "new file.txt").rename(root / "renamed file.txt")
    (root / "tracked.txt").unlink()
    status("rename-delete")
    (root / ".gitignore").write_text("renamed*\n")
    status("ignore-change")
    (root / "nested/child").mkdir(parents=True)
    (root / "nested/child/new file.txt").write_text("nested\n")
    status("nested-create")
    shutil.rmtree(root / "nested")
    status("nested-delete")
    daemon.restart()
    (root / "recovered.txt").write_text("after restart\n")
    status("recovery")
    evidence(["query", "watch", "clock"], incremental=True)


def jest(root, control, daemon):
    executable = SUITE / "node_modules/jest/bin/jest.js"
    (root / "jest.config.json").write_text(
        json.dumps({"rootDir": str(root), "testMatch": ["**/*.test.js"], "cacheDirectory": str(WORK / "cache")})
    )
    (root / "value.js").write_text("module.exports = 1;\n")
    (root / "one.test.js").write_text("test('value', () => expect(require('./value')).toBe(1));\n")
    args = ["node", executable, "--config", root / "jest.config.json", "--watchman=true"]

    def execute(arguments, directory, expected):
        cursor = len(trace_rows())
        result = json.loads(run_node([*arguments, "--runInBand", "--json"], directory))
        tests = sorted(
            [
                {
                    "file": Path(test["name"]).name,
                    "status": test["status"],
                    "assertions": sorted(
                        [
                            {"name": assertion["fullName"], "status": assertion["status"]}
                            for assertion in test["assertionResults"]
                        ],
                        key=lambda item: item["name"],
                    ),
                }
                for test in result["testResults"]
            ],
            key=lambda item: item["file"],
        )
        if not result["success"] or [test["file"] for test in tests] != sorted(expected):
            raise RuntimeError(f"Unexpected Jest execution results: {tests}")
        evidence(["watch-project", "query"], since=cursor)
        return tests

    def listing(name, expected):
        cursor = len(trace_rows())
        found = {Path(p).name for p in json.loads(run_node([*args, "--listTests", "--json", "--maxWorkers=1"], root))}
        if found != expected:
            raise RuntimeError(f"Jest discovered {found}, expected {expected}")
        evidence(["watch-project", "query"], since=cursor)
        scenario(name, sorted(found))

    listing("cold", {"one.test.js"})
    scenario("execute", execute(args, root, {"one.test.js"}))
    listing("warm", {"one.test.js"})
    (root / "two.test.js").write_text("test('two', () => expect(2).toBe(2));\n")
    listing("create", {"one.test.js", "two.test.js"})
    (root / "one.test.js").rename(root / "renamed.test.js")
    (root / "two.test.js").unlink()
    listing("rename-delete", {"renamed.test.js"})
    (root / "value.js").write_text("module.exports = 2;\n")
    (root / "renamed.test.js").write_text("test('value', () => expect(require('./value')).toBe(2));\n")
    scenario("edit-execute", execute(args, root, {"renamed.test.js"}))
    nested = root / "nested"
    nested.mkdir()
    (nested / "child.test.js").write_text("test('child', () => expect(3).toBe(3));\n")
    (nested / "jest.config.json").write_text(
        json.dumps(
            {"rootDir": str(nested), "testMatch": ["**/*.test.js"], "cacheDirectory": str(WORK / "cache/nested")}
        )
    )
    cursor = len(trace_rows())
    found = json.loads(
        run_node(
            [
                "node",
                executable,
                "--config",
                nested / "jest.config.json",
                "--watchman=true",
                "--listTests",
                "--json",
                "--maxWorkers=1",
            ],
            nested,
        )
    )
    if [Path(p).name for p in found] != ["child.test.js"]:
        raise RuntimeError(f"Jest nested project discovered unexpected files: {found}")
    evidence(["watch-project", "query"], since=cursor)
    if not any(
        r.get("command", [])[:2] == ["watch-project", str(nested)]
        and r.get("response", {}).get("watch") == str(root)
        and r["response"].get("relative_path") == "nested"
        for r in trace_rows()[cursor:]
    ):
        raise BackendFailure("Jest nested project did not consolidate under its marked parent")
    tests = execute(
        ["node", executable, "--config", nested / "jest.config.json", "--watchman=true"], nested, {"child.test.js"}
    )
    scenario("nested-root", {"discovered": ["child.test.js"], "test_results": tests, "relative_path": "nested"})
    daemon.restart()
    (nested / "child.test.js").unlink()
    listing("recovery", {"renamed.test.js"})
    evidence(["watch-project", "query"], incremental=True)


def subscription_ready(name, pid=None):
    return any(
        row.get("response", {}).get("subscribe") == name and (pid is None or row.get("client_pid") == pid)
        for row in trace_rows()
    )


def django_watches_ready(pid):
    rows = [row for row in trace_rows() if row.get("client_pid") == pid]
    finished = [i for i, row in enumerate(rows) if row.get("django_request_finished")]
    return bool(finished) and any(row.get("django_watches_ready") for row in rows[finished[-1] + 1 :])


def django_received_change(path, since):
    expected_subscriptions = {f"files:{path.parent}", f"glob:{path.parent}"}
    for row in trace_rows()[since:]:
        event = row.get("received")
        if not isinstance(event, dict) or event.get("subscription") not in expected_subscriptions:
            continue
        if any(Path(name).name == path.name for name in event.get("files", []) if isinstance(name, str)):
            return True
    return False


def wait_for_django_file_change(path, trace_cursor, log_offset, description):
    def processed():
        log = (RESULTS / "django.log").read_text()[log_offset:]
        return django_received_change(path, trace_cursor) and any(
            f"{path} notified as changed." in line for line in log.splitlines()
        )

    wait_for(processed, description)


def django_reloader_count():
    return (RESULTS / "django.log").read_text().count("Watching for file changes with WatchmanReloader")


def watchman_make_invocations(path):
    return read_rows(path)


def watchman_make_connection_failure(row):
    command = row.get("command")
    if not isinstance(command, list) or not command or command[0] != "version":
        return False
    error = str(row.get("error", "")).lower()
    return "unable to connect to" in error and any(
        reason in error
        for reason in (
            "no such file or directory",
            "connection refused",
            "errno 2",
            "errno 111",
        )
    )


def watchman_make(root, control, daemon):
    utility = SUITE / "watchman-make"
    if not utility.is_file() or not os.access(utility, os.X_OK):
        raise FileNotFoundError(f"Upstream watchman-make is unavailable: {utility}")

    # Match upstream's default and use that configured interval for quiet checks.
    settle_seconds = 0.2
    invocation_log = RESULTS / "watchman-make-invocations.jsonl"
    invocation_log.write_text("")
    command = WORK / "bin/watchman-make-command.py"
    command.write_text(
        "#!/usr/bin/env python3\n"
        "import json\n"
        "from pathlib import Path\n"
        f"root = Path({str(root)!r})\n"
        f"output = Path({str(invocation_log)!r})\n"
        "sources = {path.relative_to(root).as_posix(): path.read_text(encoding='utf-8')\n"
        "           for path in sorted(root.rglob('*.py'))}\n"
        "with output.open(encoding='utf-8') as previous:\n"
        "    count = sum(1 for _ in previous) + 1\n"
        "with output.open('a', encoding='utf-8') as log:\n"
        "    log.write(json.dumps({'invocation_count': count, 'sources': sources},\n"
        "                         sort_keys=True) + '\\n')\n"
    )
    command.chmod(0o700)

    bootstrap = (
        PYWATCHMAN_TRACE + "import runpy\n"
        "script = sys.argv[1]\n"
        "sys.argv = [script, *sys.argv[2:]]\n"
        "runpy.run_path(script, run_name='__main__')\n"
    )
    args = [
        sys.executable,
        "-c",
        bootstrap,
        str(utility),
        "--pattern",
        "**/*.py",
        "--settle",
        str(settle_seconds),
        "--run",
        str(command),
        "--root",
        str(root),
    ]
    with (RESULTS / "commands.log").open("ab") as log:
        log.write((repr(args) + "\n").encode())
    trace_start = len(trace_rows())
    process = start(args, "watchman-make.log", cwd=root)

    def require_running(description):
        if process.poll() is not None:
            raise RuntimeError(
                f"watchman-make exited during {description} ({process.returncode}); "
                "see watchman-make.log and trace.jsonl"
            )

    if control == "negative":
        socket_path = Path(os.environ["WATCHMAN_SOCK"])
        if socket_path.exists():
            raise RuntimeError("Negative watchman-make control unexpectedly has a daemon socket")
        wait_for(lambda: process.poll() is not None, "watchman-make connection failure", timeout=10)
        rows = [
            row
            for row in trace_rows()[trace_start:]
            if row.get("client_pid") == process.pid and watchman_make_connection_failure(row)
        ]
        output = (RESULTS / "watchman-make.log").read_text()
        if (
            process.returncode != 1
            or not rows
            or rows[-1]["error"] not in output
            or "SocketConnectError" not in output
            or socket_path.exists()
        ):
            raise RuntimeError(
                "watchman-make did not report its native missing-socket connection failure; "
                "see watchman-make.log and trace.jsonl"
            )
        raise BackendFailure(f"watchman-make rejected the absent daemon: {rows[-1]['error']}")

    def subscribed():
        require_running("subscription setup")
        return subscription_ready("RunTarget", process.pid)

    wait_for(subscribed, "watchman-make subscription acknowledgment")

    def completed_invocation(count, description):
        def complete():
            require_running(description)
            rows = watchman_make_invocations(invocation_log)
            output = (RESULTS / "watchman-make.log").read_text()
            executions = output.count("# Execute:")
            waiting = output.count("# waiting for changes")
            if len(rows) > count or executions > count:
                raise RuntimeError(f"watchman-make ran too many commands during {description}")
            if (
                len(rows) == count
                and executions == count
                and waiting >= count + 1
                and rows[-1].get("invocation_count") == count
            ):
                return rows[-1]
            return None

        return wait_for(complete, f"watchman-make command completion after {description}")

    def wait_quiet(count, description):
        time.sleep(settle_seconds)
        require_running(description)
        rows = watchman_make_invocations(invocation_log)
        executions = (RESULTS / "watchman-make.log").read_text().count("# Execute:")
        if len(rows) != count or executions != count:
            raise RuntimeError(
                f"watchman-make invocation count changed during {description}: "
                f"commands={len(rows)}, executions={executions}, expected={count}"
            )
        return rows[-1] if rows else None

    initial_source = root / "src/main.py"
    initial_source.parent.mkdir(parents=True)
    initial_source.write_text("initial\n")
    initial = completed_invocation(1, "initial matching file creation")
    if initial["sources"] != {"src/main.py": "initial\n"}:
        raise RuntimeError(f"watchman-make initial command saw unexpected sources: {initial}")
    scenario("initial-run", initial)

    initial_source.write_text("matching edit\n")
    edited = completed_invocation(2, "matching edit")
    if edited["sources"] != {"src/main.py": "matching edit\n"}:
        raise RuntimeError(f"watchman-make missed matching edit content: {edited}")
    scenario("matching-edit", edited)

    nonmatching = root / "notes.txt"
    nonmatching.write_text("does not match **/*.py\n")
    unchanged = wait_quiet(2, "nonmatching edit quiet period")
    if unchanged != edited:
        raise RuntimeError("watchman-make command output changed after a nonmatching edit")
    scenario(
        "nonmatching-edit",
        {
            "invocation_count": 2,
            "sources": unchanged["sources"],
            "nonmatching_content": nonmatching.read_text(),
        },
    )

    nested_source = root / "nested/deep/new.py"
    nested_source.parent.mkdir(parents=True)
    nested_source.write_text("nested glob match\n")
    nested = completed_invocation(3, "nested glob match")
    expected_nested = {"nested/deep/new.py": "nested glob match\n", "src/main.py": "matching edit\n"}
    if nested["sources"] != expected_nested:
        raise RuntimeError(f"watchman-make nested glob saw unexpected sources: {nested}")
    scenario("nested-create", nested)

    temporary = initial_source.with_name(initial_source.name + ".tmp")
    temporary.write_text("atomic save content\n")
    temporary.replace(initial_source)
    atomic = completed_invocation(4, "atomic save")
    expected_atomic = {**expected_nested, "src/main.py": "atomic save content\n"}
    if atomic["sources"] != expected_atomic:
        raise RuntimeError(f"watchman-make atomic save missed new content: {atomic}")
    scenario("atomic-save", atomic)

    initial_source.write_text("settled burst final\n")
    (root / "nested/deep/second.py").write_text("settled burst second\n")
    (root / "nested/deep/third.py").write_text("settled burst third\n")
    burst = completed_invocation(5, "rapid matching burst")
    settled = wait_quiet(5, "settled burst quiet period")
    expected_burst = {
        "nested/deep/new.py": "nested glob match\n",
        "nested/deep/second.py": "settled burst second\n",
        "nested/deep/third.py": "settled burst third\n",
        "src/main.py": "settled burst final\n",
    }
    if burst["sources"] != expected_burst or settled != burst:
        raise RuntimeError(f"watchman-make did not settle burst into one command: {burst}")
    scenario("settled-burst", burst)
    evidence(["watch-project", "clock", "subscribe"], live=True, since=trace_start)


def buck2_command(binary, env, root, label, args, check=True, save_stdout=True):
    command = [str(binary), *[str(arg) for arg in args]]
    result = subprocess.run(
        command, cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=30, check=False
    )
    if save_stdout:
        (RESULTS / f"buck2-{label}.stdout").write_bytes(result.stdout)
    (RESULTS / f"buck2-{label}.stderr").write_bytes(result.stderr)
    with (RESULTS / "commands.log").open("ab") as log:
        log.write((repr(command) + f" (exit {result.returncode})\n").encode())
        log.write(result.stderr + (result.stdout if save_stdout else b"[stdout saved in event log artifact]\n") + b"\n")
    if check and result.returncode:
        raise RuntimeError(
            f"Buck2 command failed ({result.returncode}): {command}; {result.stderr.decode(errors='replace')}"
        )
    return result


def buck2_event_summary(text):
    entries = []
    for line in text.splitlines():
        if line.strip():
            try:
                entries.append(json.loads(line))
            except json.JSONDecodeError as error:
                raise RuntimeError(f"Buck2 event log contained invalid JSON: {error}") from error

    header = next((entry for entry in entries if "command_line_args" in entry), None)
    if header is None or "build" not in header["command_line_args"] or "//:combined" not in header["command_line_args"]:
        raise RuntimeError("Buck2 event log did not describe the fixture build")

    providers = []
    versions = set()
    fresh_instances = []
    watcher_events = []
    action_count = 0
    daemon_ids = set()
    for entry in entries:
        event = entry.get("Event")
        if not isinstance(event, dict):
            continue
        event_data = event.get("data", {})
        start = event_data.get("SpanStart", {}).get("data", {})
        end = event_data.get("SpanEnd", {}).get("data", {})
        if "ActionExecution" in start:
            action_count += 1
        command = start.get("Command")
        if isinstance(command, dict):
            daemon_id = command.get("metadata", {}).get("daemon_uuid")
            if daemon_id:
                daemon_ids.add(daemon_id)
        watcher = start.get("FileWatcher")
        if isinstance(watcher, dict):
            providers.append(watcher.get("provider"))
        watcher_end = end.get("FileWatcher", {})
        stats = watcher_end.get("stats")
        if not isinstance(stats, dict):
            continue
        version = stats.get("watchman_version")
        if version:
            versions.add(version)
        fresh_instances.append(bool(stats.get("fresh_instance")))
        for change in stats.get("events", []):
            watcher_events.append(
                {
                    "path": change.get("path", "").removeprefix("root//"),
                    "event": change.get("event"),
                    "kind": change.get("kind"),
                }
            )

    return {
        "providers": providers,
        "watchman_versions": sorted(versions),
        "fresh_instances": fresh_instances,
        "events": watcher_events,
        "action_count": action_count,
        "daemon_ids": sorted(daemon_ids),
    }


def buck2_read_event_log(binary, env, root, label):
    path_result = buck2_command(binary, env, root, f"{label}-log-path", ["log", "path"])
    paths = [line.strip() for line in path_result.stdout.decode(errors="replace").splitlines() if line.strip()]
    if len(paths) != 1:
        raise RuntimeError(f"Buck2 returned an invalid event-log path: {paths}")
    event_path = Path(paths[0])
    if not event_path.is_absolute():
        event_path = root / event_path
    if not event_path.is_file():
        raise RuntimeError(f"Buck2 event log is missing: {event_path}")

    artifact = RESULTS / f"buck2-{label}.events.pb.zst"
    shutil.copyfile(event_path, artifact)
    shown = buck2_command(binary, env, root, f"{label}-log-show", ["log", "show", event_path], save_stdout=False)
    summary = buck2_event_summary(shown.stdout.decode(errors="replace"))
    summary["event_log"] = artifact.name
    return summary


def buck2_require_watchman(summary, require_version=True):
    # In Buck2's event schema provider 0 is FileWatcherProvider::Watchman.
    if not summary["providers"] or any(provider != 0 for provider in summary["providers"]):
        raise BackendFailure(f"Buck2 event log did not select Watchman: {summary['providers']}")
    if require_version and not summary["watchman_versions"]:
        raise BackendFailure("Buck2 event log has no connected Watchman version")


def buck2_build(binary, env, root, label):
    result = buck2_command(binary, env, root, label, ["build", "--show-output", "//:combined"])
    summary = buck2_read_event_log(binary, env, root, label)
    output_lines = [
        line.split(maxsplit=1) for line in result.stdout.decode(errors="replace").splitlines() if line.strip()
    ]
    if len(output_lines) != 1 or len(output_lines[0]) != 2:
        raise RuntimeError(f"Buck2 returned unexpected build outputs: {output_lines}")
    target, output_name = output_lines[0]
    if target != "root//:combined":
        raise RuntimeError(f"Buck2 built an unexpected target: {target}")
    output_path = Path(output_name)
    if not output_path.is_absolute():
        output_path = root / output_path
    if not output_path.resolve().is_relative_to((root / "buck-out").resolve()):
        raise RuntimeError(f"Buck2 output is outside the isolated build directory: {output_path}")
    if output_path.name != "combined.txt" or not output_path.is_file():
        raise RuntimeError(f"Buck2 combined output is missing: {output_path}")

    actual = output_path.read_text(encoding="utf-8")
    sources = sorted((root / "inputs").rglob("*.txt"))
    expected = "".join(path.read_text(encoding="utf-8") for path in sources)
    if not sources or actual != expected:
        raise RuntimeError(f"Buck2 output did not match its globbed inputs: {actual!r} != {expected!r}")
    return {"target": "//:combined", "outputs": {output_path.name: actual}}, summary


def buck2(root, control, daemon):
    shutil.copytree(SUITE / "buck2", root, dirs_exist_ok=True)
    (root / ".buckconfig").write_text("[cells]\n  root = .\n\n[buck2]\n  file_watcher = watchman\n")
    (root / ".buckroot").touch()
    (root / ".watchmanconfig").write_text("{}\n")
    pin = json.loads((SUITE / "buck2.json").read_text())
    binary = BUCK2_BINARY.resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise FileNotFoundError(f"Pinned Buck2 executable is unavailable: {binary}")

    env = os.environ.copy()
    env["BUCK_ISOLATION_DIR"] = "downstream-buck2"
    buck2_started = False
    cleanup_error = None
    evidence_record: dict[str, Any] = {"pin": pin, "invocations": []}

    def save_evidence():
        (RESULTS / "buck2-evidence.json").write_text(json.dumps(evidence_record, indent=2) + "\n")

    def record(label, summary, reference_daemon=None):
        daemon_ids = summary.pop("daemon_ids")
        if len(daemon_ids) != 1:
            raise RuntimeError(f"Buck2 did not retain one build daemon for {label}: {daemon_ids}")
        same_daemon = reference_daemon is None or daemon_ids[0] == reference_daemon
        if not same_daemon:
            raise RuntimeError(f"Buck2 changed build daemons during the {label} scenario")
        summary["same_buck2_daemon"] = same_daemon
        evidence_record["invocations"].append({"scenario": label, **summary})
        save_evidence()
        return daemon_ids[0]

    try:
        version_result = buck2_command(binary, env, root, "version", ["--version"])
        version = version_result.stdout.decode(errors="replace").strip()
        if version != "buck2 " + pin["version"]:
            raise RuntimeError(f"Unexpected Buck2 version: {version!r}; expected {pin['version']!r}")
        evidence_record["version"] = version
        save_evidence()

        buck2_started = True
        if control == "negative":
            result = buck2_command(
                binary, env, root, "negative", ["build", "--show-output", "//:combined"], check=False
            )
            summary = buck2_read_event_log(binary, env, root, "negative")
            buck2_require_watchman(summary, require_version=False)
            output = (result.stdout + result.stderr).decode(errors="replace")
            required_errors = (
                "SyncableQueryHandler returned an error",
                "No Watchman connection",
                "Failed to connect to Watchman",
            )
            if (
                result.returncode == 0
                or "BUILD SUCCEEDED" in output
                or any(marker not in output for marker in required_errors)
                or summary["action_count"] != 0
                or Path(os.environ["WATCHMAN_SOCK"]).exists()
            ):
                raise RuntimeError(
                    "Buck2 negative control did not fail at its selected Watchman connection; "
                    "see buck2-negative.stderr and buck2-negative.events.pb.zst"
                )
            evidence_record["negative_failure"] = {
                "exit_code": result.returncode,
                "watchman_error": True,
                "action_count": summary["action_count"],
                "event_log": summary["event_log"],
            }
            save_evidence()
            raise BackendFailure("Buck2's forced Watchman provider rejected the missing daemon")

        invocations = []

        def build(label, expected_actions, required_events=(), require_fresh=False):
            value, summary = buck2_build(binary, env, root, label)
            buck2_require_watchman(summary)
            if summary["action_count"] != expected_actions:
                raise RuntimeError(
                    f"Buck2 {label} executed {summary['action_count']} actions; expected {expected_actions}"
                )
            event_paths = {event["path"] for event in summary["events"]}
            missing = set(required_events) - event_paths
            if missing:
                raise BackendFailure(f"Buck2 Watchman event log missed {label} paths: {missing}")
            if require_fresh and not any(summary["fresh_instances"]):
                raise BackendFailure("Buck2 did not report a Watchman fresh instance after restart")
            reference = invocations[0]["daemon_id"] if invocations else None
            daemon_id = record(label, summary, reference)
            invocations.append({"scenario": label, "daemon_id": daemon_id})
            scenario(label, value)
            return value

        build("cold", expected_actions=1)
        cold_output = json.loads(SCENARIO_FILE.read_text())["cold"]
        warm_output = build("warm", expected_actions=0)
        if warm_output != cold_output:
            raise RuntimeError("Buck2 warm build output changed without source mutations")

        (root / "inputs/alpha.txt").write_text("alpha edited\n")
        build("edit", expected_actions=1, required_events=("inputs/alpha.txt",))

        (root / "inputs/gamma.txt").write_text("gamma created\n")
        build("create", expected_actions=1, required_events=("inputs/gamma.txt",))

        (root / "inputs/gamma.txt").rename(root / "inputs/renamed.txt")
        (root / "inputs/beta.txt").unlink()
        build(
            "rename-delete",
            expected_actions=1,
            required_events=("inputs/gamma.txt", "inputs/renamed.txt", "inputs/beta.txt"),
        )

        nested = root / "inputs/nested/deep"
        nested.mkdir(parents=True)
        (nested / "delta.txt").write_text("delta in nested directory\n")
        build(
            "directory-change",
            expected_actions=1,
            required_events=("inputs/nested", "inputs/nested/deep", "inputs/nested/deep/delta.txt"),
        )

        daemon.restart()
        (root / "inputs/renamed.txt").write_text("gamma after daemon recovery\n")
        build("daemon-recovery", expected_actions=1, require_fresh=True)
    finally:
        if buck2_started:
            try:
                stopped = buck2_command(binary, env, root, "kill", ["kill"], check=False)
                if stopped.returncode:
                    cleanup_error = f"Buck2 daemon cleanup failed: {stopped.stderr.decode(errors='replace')}"
            except Exception as error:  # noqa: BLE001 - any cleanup failure is reported below
                cleanup_error = f"Buck2 daemon cleanup failed: {error}"
            if cleanup_error:
                raise RuntimeError(cleanup_error)


def django(root, control, daemon):
    (root / "sitecustomize.py").write_text(PYWATCHMAN_TRACE + "trace_clients.observe_django()\n")
    (root / "settings.py").write_text(
        "SECRET_KEY='sandbox'\nDEBUG=True\nALLOWED_HOSTS=['127.0.0.1']\nROOT_URLCONF='urls'\n"
        "INSTALLED_APPS=['fixture_app']\n"
        f"TEMPLATES=[{{'BACKEND':'django.template.backends.django.DjangoTemplates','DIRS':[{str(root / 'templates')!r}], 'APP_DIRS':True}}]\n"
        "LOGGING={'version':1,'disable_existing_loggers':False,'handlers':{'console':{'class':'logging.StreamHandler'}},"
        "'loggers':{'django.utils.autoreload':{'handlers':['console'],'level':'DEBUG'}}}\n"
    )
    (root / "urls.py").write_text("from django.urls import path\nfrom views import view\nurlpatterns=[path('',view)]\n")
    view = root / "views.py"
    app = root / "fixture_app"
    app.mkdir()
    (app / "__init__.py").write_text("")
    model = app / "models.py"
    model.write_text("VALUE = ''\n")
    templates = root / "templates"
    templates.mkdir()
    template = templates / "view.html"
    template.write_text("{{ value }}:{{ pid }}")

    def source(value):
        return (
            "import os\nfrom django.http import HttpResponse\nfrom django.template.loader import render_to_string\n"
            "from fixture_app.models import VALUE\n"
            f"def view(request):\n    return HttpResponse(render_to_string('view.html', {{'value':VALUE or {value!r},'pid':os.getpid()}}))\n"
        )

    view.write_text(source("before"))
    env_path = os.environ.get("PYTHONPATH", "")
    os.environ["PYTHONPATH"] = str(root)
    os.environ["DJANGO_SETTINGS_MODULE"] = "settings"
    process = start(
        [sys.executable, "-m", "django", "runserver", "127.0.0.1:8000", "--nothreading"], "django.log", root
    )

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
    scenario("initial", {"body": "before", "backend": "WatchmanReloader"})
    # Subscribe must be established before the mutation, including module imports.
    wait_for(lambda: subscription_ready(f"files:{root}", body_pid(before)), "Django subscribe")
    before_pid = body_pid(before)
    wait_for(lambda: django_watches_ready(before_pid), "Django completes watch updates after the initial HTTP request")
    trace_cursor = len(trace_rows())
    log_offset = len((RESULTS / "django.log").read_text())
    reloader_count = django_reloader_count()
    temporary = root / "views.py.new"
    temporary.write_text(source("after"))
    temporary.replace(view)
    wait_for_django_file_change(view, trace_cursor, log_offset, "Django processes the atomic view change")
    wait_for(
        lambda: django_reloader_count() > reloader_count,
        "Django starts replacement WatchmanReloader after the atomic view change",
    )
    after = wait_for(response, "Django HTTP ready after atomic-save reload")
    if not after or not after.startswith("after:") or body_pid(after) == before_pid:
        raise RuntimeError(f"Django atomic-save did not serve the changed view in a new child: {after}")
    scenario("atomic-save", {"body": "after", "child_restarted": True})
    (RESULTS / "http.json").write_text(json.dumps({"before": before, "after": after}) + "\n")
    wait_for(lambda: subscription_ready(f"files:{root}", body_pid(after)), "Django resubscribe after atomic save")
    wait_for(
        lambda: subscription_ready(f"files:{app}", body_pid(after)), "Django model subscription before syntax error"
    )
    wait_for(lambda: django_watches_ready(body_pid(after)), "Django completes watch updates before the syntax error")
    cursor = len(trace_rows())
    log_offset = len((RESULTS / "django.log").read_text())
    # django.setup() records failed model imports before the reloader starts.
    # A URLconf import can fail after its first subscription is already built.
    model.write_text("VALUE = (\n")
    wait_for_django_file_change(model, cursor, log_offset, "Django processes the model syntax error")
    wait_for(lambda: "SyntaxError" in (RESULTS / "django.log").read_text()[log_offset:], "Django reports syntax error")
    scenario("syntax-error", {"reported": "SyntaxError"})
    wait_for(
        lambda: (
            "WatchmanReloader" in (RESULTS / "django.log").read_text()[log_offset:]
            and any(
                r.get("response", {}).get("subscribe") == f"files:{app}"
                and r.get("client_pid") != body_pid(after)
                and "models.py" in str(r.get("command"))
                for r in trace_rows()[cursor:]
            )
        ),
        "Django watches failed import",
    )
    cursor = len(trace_rows())
    log_offset = len((RESULTS / "django.log").read_text())
    reloader_count = django_reloader_count()
    model.write_text("VALUE = 'repaired'\n")
    wait_for_django_file_change(model, cursor, log_offset, "Django processes the syntax repair")
    wait_for(
        lambda: django_reloader_count() > reloader_count,
        "Django starts replacement WatchmanReloader after the syntax repair",
    )
    repaired = wait_for(response, "Django HTTP ready after syntax repair")
    if not repaired or not repaired.startswith("repaired:"):
        raise RuntimeError(f"Django did not serve the repaired model: {repaired}")
    if body_pid(repaired) == body_pid(after):
        raise RuntimeError("Django syntax repair did not replace the serving child")
    scenario("syntax-repair", {"body": "repaired", "child_restarted": True})
    wait_for(
        lambda: any(
            r.get("command", [None])[0] == "subscribe"
            and str(templates) in str(r["command"])
            and r.get("client_pid") == body_pid(repaired)
            and r.get("response", {}).get("subscribe")
            for r in trace_rows()[cursor:]
        ),
        "Django template subscription",
    )
    wait_for(
        lambda: django_watches_ready(body_pid(repaired)),
        "Django completes subscription updates after the last HTTP request",
    )
    cursor = len(trace_rows())
    log_offset = len((RESULTS / "django.log").read_text())
    template.write_text("template-changed:{{ pid }}")
    wait_for_django_file_change(template, cursor, log_offset, "Django processes the template change")
    if not any(
        f"{template} notified as changed." in line and "True" in line
        for line in (RESULTS / "django.log").read_text()[log_offset:].splitlines()
    ):
        raise RuntimeError("Django template change did not suppress a child restart")
    templated = response()
    if not templated or not templated.startswith("template-changed:"):
        raise RuntimeError(f"Django did not refresh its template cache: {templated}")
    if body_pid(templated) != body_pid(repaired):
        raise RuntimeError("Django restarted instead of refreshing its template cache")
    evidence([], live=True, since=cursor)
    scenario("template-change", {"body": "template-changed", "child_restarted": False})
    os.environ["PYTHONPATH"] = env_path
    evidence(["watch-project", "clock", "subscribe"], live=True)


def mercurial(root, control, daemon):
    run_hg(["hg", "init"], root)
    config = root / ".hg/hgrc"
    config.write_text(
        f"[ui]\nusername = sandbox\n[extensions]\nfsmonitor =\ntrace = {SUITE / 'trace_clients.py'}\n"
        f"[fsmonitor]\nwatchman_exe = {WORK / 'bin/watchman'}\nmode = paranoid\n"
    )
    (root / "tracked.txt").write_text("initial\n")
    (root / ".hgignore").write_text("syntax: glob\nignored*\n")
    run_hg(["hg", "add"], root)
    run_hg(["hg", "commit", "-m", "initial"], root)

    def status(name):
        cursor = len(trace_rows())
        run_hg(["hg", "--debug", "status", "-0"], root)
        # --debug also writes diagnostics to stdout: compare the plain status run.
        watched = run_hg(["hg", "status", "-0"], root)
        scanned = run_hg(["hg", "--config", "extensions.fsmonitor=!", "status", "-0"], root)
        if watched != scanned:
            raise RuntimeError(f"Mercurial fsmonitor status differs from scan: {watched!r} != {scanned!r}")
        evidence(["query"], since=cursor)
        scenario(name, watched.hex())

    (root / "tracked.txt").write_text("second\n")
    run_hg(["hg", "commit", "-m", "second"], root)
    for mode in ("paranoid", "on"):
        config.write_text(config.read_text().replace("mode = paranoid", f"mode = {mode}"))
        run_hg(["hg", "update", "--clean", "-r", "1"], root)
        for name in ("new file.txt", "renamed file.txt", "ignored.txt", "recovered.txt"):
            (root / name).unlink(missing_ok=True)
        status(f"{mode}-cold")
        status(f"{mode}-warm")
        (root / "tracked.txt").write_text("modified\n")
        (root / "new file.txt").write_text("new\n")
        (root / "ignored.txt").write_text("ignored\n")
        status(f"{mode}-edit-create-ignore")
        (root / "new file.txt").rename(root / "renamed file.txt")
        (root / "tracked.txt").unlink()
        status(f"{mode}-rename-delete")
        (root / ".hgignore").write_text("syntax: glob\nrenamed*\n")
        status(f"{mode}-ignore-change")
        cursor = len(trace_rows())
        run_hg(["hg", "update", "--clean", "-r", "0"], root)
        evidence(["state-enter", "state-leave"], since=cursor)
        status(f"{mode}-update")
        daemon.restart()
        (root / "recovered.txt").write_text("after restart\n")
        status(f"{mode}-recovery")
    evidence(["query", "clock", "state-enter", "state-leave"], incremental=True)


def unison_tree(root):
    tree = {}
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        if (
            path.name == ".watchmanconfig"
            or path.name.startswith(".watchman-cookie-")
            or (path.name.startswith(".unison.") and path.name.endswith(".unison.tmp"))
        ):
            continue
        tree[path.relative_to(root).as_posix()] = path.read_text(encoding="utf-8")
    return tree


def unison_directories(root):
    directories = []
    for path in sorted(root.rglob("*")):
        if not path.is_dir():
            continue
        relative = path.relative_to(root)
        if any(part.startswith(".watchman-cookie-") for part in relative.parts):
            continue
        directories.append(relative.as_posix())
    return directories


def expected_unison_directories(files):
    directories = set()
    for filename in files:
        directories.update(parent.as_posix() for parent in Path(filename).parents if parent != Path("."))
    return sorted(directories)


def unison_snapshot(left, right, expected, operation, process):
    expected_tree = {"files": expected, "directories": expected_unison_directories(expected)}

    def snapshot(root):
        return {"files": unison_tree(root), "directories": unison_directories(root)}

    def synchronized():
        if process.poll() is not None:
            raise RuntimeError(f"Unison exited during {operation}; see unison.log")
        return snapshot(left) == expected_tree and snapshot(right) == expected_tree

    wait_for(synchronized, f"Unison replicas after {operation}", timeout=45)
    left_tree = snapshot(left)
    right_tree = snapshot(right)
    if left_tree != expected_tree or right_tree != expected_tree:
        raise RuntimeError(
            f"Unison replica mismatch after {operation}: "
            f"left={left_tree!r}, right={right_tree!r}, expected={expected_tree!r}"
        )
    return {"left": left_tree, "right": right_tree}


def unison_watch_ready(roots, since=0):
    subscriptions = set()
    clocks = set()
    rows = trace_rows()[since:]
    for row in rows:
        command = row.get("command")
        response = row.get("response")
        if not succeeded(row) or not isinstance(command, list) or not isinstance(response, dict):
            continue
        if command[0] == "subscribe" and response.get("subscribe") and len(command) > 1:
            subscriptions.add(command[1])
        elif command[0] == "clock" and len(command) > 1:
            clocks.add(command[1])
    return roots <= subscriptions & clocks


def unison_live_path(path, since=0):
    expected = Path(path).as_posix()
    for row in trace_rows()[since:]:
        event = row.get("received")
        if not isinstance(event, dict) or not event.get("subscription"):
            continue
        for item in event.get("files", []):
            name = item.get("name") if isinstance(item, dict) else item
            if isinstance(name, str) and Path(name).as_posix() == expected:
                return True
    return False


def unison(root, control, daemon):
    helper = RUST_UNISON_FSMONITOR.resolve()
    if not helper.is_file() or not os.access(helper, os.X_OK):
        raise FileNotFoundError(f"Unison fsmonitor helper is not executable: {helper}")
    helper_link = WORK / "bin/unison-fsmonitor"
    helper_link.symlink_to(helper)
    app_path = str(WORK / "bin") + os.pathsep + os.environ.get("PATH", "")
    selected_helper = shutil.which("unison-fsmonitor", path=app_path)
    if selected_helper is None or Path(selected_helper).resolve() != helper:
        raise RuntimeError(f"Unison PATH selected an unexpected helper: {selected_helper}")
    (RESULTS / "unison-helper.json").write_text(
        json.dumps(
            {
                "path_entry": "bin/unison-fsmonitor",
                "resolved_helper": str(helper),
            },
            indent=2,
        )
        + "\n"
    )

    unison_bin = shutil.which("unison")
    if not unison_bin:
        raise FileNotFoundError("Unison executable is unavailable")
    home = WORK / "home"
    (home / ".unison").mkdir(parents=True, exist_ok=True)
    left, right = root / "left", root / "right"
    for replica in (left, right):
        replica.mkdir(parents=True, exist_ok=True)
        (replica / ".watchmanconfig").write_text("{}\n")

    app_env = os.environ.copy()
    app_env.pop("UNISON_FSMONITOR_WATCHMAN", None)
    app_env.update(
        {
            "HOME": str(home),
            "PATH": app_path,
            "UNISON_FSMONITOR_BACKEND": "watchman",
            "RUST_LOG": "unison_fsmonitor=debug",
        }
    )
    if control == "negative":
        missing_socket = WORK / "runtime/daemon/no-watchman.sock"
        app_env["WATCHMAN_SOCK"] = str(missing_socket)
        process = start([unison_bin, str(left), str(right), "-batch", "-repeat", "watch"], "unison.log", env=app_env)

        def backend_refused():
            output = (RESULTS / "unison.log").read_text()
            return "selected forced Watchman backend" in output and "unison-fsmonitor: backend error" in output

        wait_for(backend_refused, "forced Watchman backend refusal", timeout=20)
        if missing_socket.exists() or Path(os.environ["WATCHMAN_SOCK"]).exists():
            raise RuntimeError("Negative Unison control unexpectedly had a daemon endpoint")
        raise BackendFailure("forced Watchman helper refused the missing isolated daemon")

    proxy_socket = WORK / "runtime/unison-watchman.sock"
    observer = start(
        [
            sys.executable,
            SUITE / "trace_socket.py",
            proxy_socket,
            os.environ["WATCHMAN_SOCK"],
            TRACE,
        ],
        "unison-observer.log",
    )
    wait_for(
        lambda: proxy_socket.is_socket() or observer.poll() is not None, "Unison Watchman observer socket", timeout=5
    )
    if observer.poll() is not None:
        raise RuntimeError("Unison Watchman observer exited during startup; see unison-observer.log")
    app_env["WATCHMAN_SOCK"] = str(proxy_socket)
    trace_start = len(trace_rows())
    process = start([unison_bin, str(left), str(right), "-batch", "-repeat", "watch"], "unison.log", env=app_env)
    roots = {str(left.resolve()), str(right.resolve())}

    def wait_watch_ready(description, since=None):
        cursor = len(trace_rows()) if since is None else since

        def ready():
            output = (RESULTS / "unison.log").read_text()
            if "Watchman recovery exhausted; helper will terminate" in output:
                raise RuntimeError(
                    f"Native Unison helper exhausted Watchman recovery before {description}; see unison.log"
                )
            if process.poll() is not None:
                raise RuntimeError(f"Unison exited before {description}; see unison.log")
            return unison_watch_ready(roots, cursor)

        wait_for(ready, f"Unison helper readiness before {description}", timeout=45)
        return cursor

    wait_watch_ready("initial synchronization", trace_start)

    empty = {}
    initial = unison_snapshot(left, right, empty, "initial synchronization", process)
    scenario("initial", initial)

    expected = {"left.txt": "left created\n"}
    wait_watch_ready("left create")
    (left / "left.txt").write_text(expected["left.txt"])
    left_created = unison_snapshot(left, right, expected, "left create", process)
    expected["left.txt"] = "left edited from right\n"
    wait_watch_ready("right-side edit")
    (right / "left.txt").write_text(expected["left.txt"])
    left_edited = unison_snapshot(left, right, expected, "right-side edit", process)
    scenario("left-create-edit", {"create": left_created, "edit": left_edited})

    expected["right.txt"] = "right created\n"
    wait_watch_ready("right create")
    (right / "right.txt").write_text(expected["right.txt"])
    right_created = unison_snapshot(left, right, expected, "right create", process)
    expected["right.txt"] = "right edited from left\n"
    wait_watch_ready("left-side edit")
    (left / "right.txt").write_text(expected["right.txt"])
    right_edited = unison_snapshot(left, right, expected, "left-side edit", process)
    scenario("right-create-edit", {"create": right_created, "edit": right_edited})

    temporary = left / "left.txt.new"
    wait_watch_ready("atomic save")
    temporary.write_text("left saved atomically\n")
    temporary.replace(left / "left.txt")
    expected["left.txt"] = "left saved atomically\n"
    atomic_save = unison_snapshot(left, right, expected, "atomic save", process)
    scenario("atomic-save", atomic_save)

    wait_watch_ready("rename")
    (left / "left.txt").rename(left / "renamed.txt")
    expected["renamed.txt"] = expected.pop("left.txt")
    renamed = unison_snapshot(left, right, expected, "rename", process)
    wait_watch_ready("delete")
    (right / "right.txt").unlink()
    del expected["right.txt"]
    deleted = unison_snapshot(left, right, expected, "delete", process)
    scenario("rename-delete", {"rename": renamed, "delete": deleted})

    nested = left / "nested/deep"
    wait_watch_ready("nested create")
    nested.mkdir(parents=True)
    nested_file = nested / "new.txt"
    nested_file.write_text("nested create\n")
    expected["nested/deep/new.txt"] = "nested create\n"
    created_nested = unison_snapshot(left, right, expected, "nested create", process)
    wait_watch_ready("nested delete")
    shutil.rmtree(right / "nested")
    del expected["nested/deep/new.txt"]
    deleted_nested = unison_snapshot(left, right, expected, "nested delete", process)
    scenario("nested-create", created_nested)
    scenario("nested-delete", deleted_nested)

    recovery_cursor = len(trace_rows())
    recovery_log_offset = len((RESULTS / "unison.log").read_text())
    daemon.restart()
    wait_watch_ready("daemon recovery change", recovery_cursor)

    def native_recovery_succeeded():
        output = (RESULTS / "unison.log").read_text()[recovery_log_offset:]
        if "Watchman recovery exhausted; helper will terminate" in output:
            raise RuntimeError("Native Unison helper exhausted Watchman recovery after daemon restart; see unison.log")
        if "Watchman recovery succeeded; scheduling conservative rescan" in output:
            return True
        if process.poll() is not None:
            raise RuntimeError("Unison exited before native Watchman recovery; see unison.log")
        return False

    wait_for(native_recovery_succeeded, "native Unison helper recovery", timeout=45)
    expected["renamed.txt"] = "change after daemon recovery\n"
    (left / "renamed.txt").write_text(expected["renamed.txt"])
    recovered = unison_snapshot(left, right, expected, "daemon recovery change", process)
    wait_for(
        lambda: unison_live_path("renamed.txt", recovery_cursor), "recovered Watchman subscription event", timeout=15
    )
    scenario("daemon-recovery", recovered)
    evidence(["watch-project", "subscribe", "clock"], live=True, since=trace_start)


def metro(root, control, daemon):
    # Running the preload itself as main would reuse its cached module and skip
    # the fixture. It instruments clients directly.
    os.environ.pop("NODE_OPTIONS")
    # Metro's bootstrap module must be in a writable watched root so original
    # Watchman can create synchronization cookies.
    shutil.copytree(SUITE / "node_modules", WORK / "node_modules")
    shutil.copy2(SUITE / "node.cjs", WORK / "node.cjs")
    (WORK / "node_modules/metro-runtime/.watchmanconfig").write_text("{}")
    process = start(["node", WORK / "node.cjs", root], "metro.log")
    recovery_started = False
    restart_cursor = None

    def metro_finished():
        nonlocal process, recovery_started, restart_cursor
        if (WORK / "restart.request").exists() and not (WORK / "restart.ready").exists():
            restart_cursor = len(trace_rows())
            daemon.restart()
            (WORK / "restart.ready").touch()
        code = process.poll()
        if code is None:
            return False
        if code:
            if control == "negative":
                reject_unreachable_daemon(trace_rows())
            if not recovery_started and restart_cursor is not None:
                errors = metro_restart_outage_errors(trace_rows()[restart_cursor:], (RESULTS / "metro.log").read_text())
                if errors:
                    (RESULTS / "metro-outage.json").write_text(
                        json.dumps(
                            {"exit_code": code, "connection_errors": errors, "application_restarted": True}, indent=2
                        )
                        + "\n"
                    )
                    recovery_started = True
                    process = start(["node", WORK / "node.cjs", root, "recover"], "metro-recovered.log")
                    return False
            error_file = RESULTS / "metro-error.json"
            log_name = "metro-recovered.log" if recovery_started else "metro.log"
            error = json.loads(error_file.read_text())["message"] if error_file.exists() else f"see {log_name}"
            raise RuntimeError("Metro parity scenario failed: " + error)
        return True

    wait_for(metro_finished, "Metro parity scenarios", 180)
    evidence(["watch-project", "clock", "subscribe"], live=True)


DRIVERS = {
    "git": git,
    "jest": jest,
    "django": django,
    "metro": metro,
    "mercurial": mercurial,
    "unison": unison,
    "watchman-make": watchman_make,
    "buck2": buck2,
}


def prepare_environment(project, lane):
    for name in ("home", "runtime", "bin", "cache", "results", "project"):
        (WORK / name).mkdir(mode=0o700, parents=True, exist_ok=True)
    os.environ["WM_BIN"] = watchman_bin(lane)
    os.environ["WATCHMAN_SOCK"] = str(WORK / "runtime/daemon/w.sock")
    # Rust creates and marks its own socket directory; precreating it would
    # intentionally trip its refusal to adopt an unmanaged directory.
    if lane == lanes_for(project)[0]:
        (WORK / "runtime/daemon").mkdir(mode=0o700)
    os.environ["WATCHMAN_CONFIG_FILE"] = str(WORK / "watchman.json")
    os.environ["WM_TRACE"] = str(TRACE)
    os.environ["PATH"] = str(WORK / "bin") + ":" + os.environ["PATH"]
    os.environ["NODE_OPTIONS"] = "--require=" + str(SUITE / "node.cjs")
    os.environ["NODE_PATH"] = str(SUITE / "node_modules")
    os.environ["GIT_TRACE_FSMONITOR"] = str(RESULTS / "git-fsmonitor.log")
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
    (WORK / "watchman.json").write_text("{}")
    (WORK / "project/.watchmanconfig").write_text("{}")
    TRACE.touch()
    wrapper = WORK / "bin/watchman"
    wrapper.write_text(f'#!/bin/sh\nexec {sys.executable} {SUITE / "watchman_shim.py"} "$@"\n')
    wrapper.chmod(0o700)


def export_artifacts():
    # Docker drops tmpfs contents when a container exits. Export evidence
    # through stdout before exit, including unsuccessful application cases.
    archive = io.BytesIO()
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as output:
        for path in sorted(RESULTS.iterdir()):
            if path.is_file() and not path.is_symlink():
                output.write(path, path.name)
    print(ARTIFACT_PREFIX + base64.b64encode(archive.getvalue()).decode(), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("project", choices=PROJECTS)
    parser.add_argument("lane", choices=LANES)
    parser.add_argument("control", choices=CONTROLS)
    project, lane, control = vars(parser.parse_args()).values()
    prepare_environment(project, lane)
    row = {"project": project, "lane": lane, "control": control, "status": "setup failure"}
    started = time.monotonic()
    try:
        if control == "negative" and Path(os.environ["WATCHMAN_SOCK"]).exists():
            raise RuntimeError("Negative control unexpectedly has a daemon socket")
        daemon = None
        if control == "positive":
            daemon = Daemon()
            preflight()
        row["status"] = "compatibility failure" if lane == "rust" else "baseline failure"
        try:
            DRIVERS[project](WORK / "project", control, daemon)
        except BackendFailure as error:
            if control != "negative":
                raise
            row.update(status="pass", negative_rejection=str(error))
        else:
            if control == "negative":
                raise RuntimeError("Negative control accepted a run with no Watchman daemon")
            values = json.loads(SCENARIO_FILE.read_text())
            if list(values) != SCENARIOS[project]:
                raise RuntimeError(f"Incomplete or unordered scenarios: {list(values)}; expected {SCENARIOS[project]}")
            row["scenarios"] = values
            row["status"] = "pass"
    except Exception as error:  # noqa: BLE001 - every scenario failure becomes a result row
        if isinstance(error, (FileNotFoundError, subprocess.TimeoutExpired)):
            row["status"] = "setup failure"
        row["error"] = str(error)
        if control == "positive":
            row["scenarios"] = json.loads(SCENARIO_FILE.read_text()) if SCENARIO_FILE.exists() else {}
            row["first_failed_scenario"] = next(
                (name for name in SCENARIOS[project] if name not in row["scenarios"]), "backend-evidence"
            )
        traceback.print_exc()
    finally:
        for process in reversed(CHILDREN):
            stop(process)
        row["duration_seconds"] = round(time.monotonic() - started, 3)
        (RESULTS / RESULT_FILE).write_text(json.dumps(row, indent=2) + "\n")
        print(json.dumps(row), flush=True)
        export_artifacts()
    return int(row["status"] != "pass")


if __name__ == "__main__":
    sys.exit(main())
