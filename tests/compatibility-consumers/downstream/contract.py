"""What the container runner, trace shims and host-side summary agree on.

Standard library only: this module is imported inside the image, by the Boat
runner and by the unit tests.
"""

import json
from pathlib import Path

WORK = Path("/work")
RESULTS = WORK / "results"
TRACE = RESULTS / "trace.jsonl"
PIDFILE = WORK / "runtime/pid"
STATEFILE = WORK / "runtime/daemon/state"
DAEMON_LOG = RESULTS / "watchman.log"
SCENARIO_FILE = RESULTS / "scenarios.json"
RESULT_FILE = "result.json"
ARTIFACT_PREFIX = "WM_ARTIFACTS "

# Where the Dockerfile installs the binaries the runner drives.
RUST_UNISON_FSMONITOR = Path("/opt/rust/bin/unison-fsmonitor")
BUCK2_BINARY = Path("/opt/buck2")

# fb-watchman connection errors that mean "no daemon is listening" (absent socket, refused connection).
DAEMON_UNREACHABLE = frozenset({"ENOENT", "ECONNREFUSED"})

SCENARIOS = {
    "git": [
        "cold",
        "warm",
        "edit-create-ignore",
        "rename-delete",
        "ignore-change",
        "nested-create",
        "nested-delete",
        "recovery",
    ],
    "jest": ["cold", "execute", "warm", "create", "rename-delete", "edit-execute", "nested-root", "recovery"],
    "django": ["initial", "atomic-save", "syntax-error", "syntax-repair", "template-change"],
    "metro": [
        "initial",
        "atomic-save",
        "create",
        "delete",
        "missing-import-recovery",
        "watch-folder",
        "daemon-recovery",
    ],
    "mercurial": [
        f"{mode}-{step}"
        for mode in ("paranoid", "on")
        for step in ("cold", "warm", "edit-create-ignore", "rename-delete", "ignore-change", "update", "recovery")
    ],
    "unison": [
        "initial",
        "left-create-edit",
        "right-create-edit",
        "atomic-save",
        "rename-delete",
        "nested-create",
        "nested-delete",
        "daemon-recovery",
    ],
    "watchman-make": [
        "initial-run",
        "matching-edit",
        "nonmatching-edit",
        "nested-create",
        "atomic-save",
        "settled-burst",
    ],
    "buck2": ["cold", "warm", "edit", "create", "rename-delete", "directory-change", "daemon-recovery"],
}
PROJECTS = tuple(SCENARIOS)
CONTROLS = ("positive", "negative")
LANES = ("original", "original_modern", "rust")


def lanes_for(project):
    """The daemons compared for a project; Metro needs suffix-set, which the 4.9 oracle lacks."""
    return ("original_modern" if project == "metro" else "original", "rust")


def cases(projects):
    """(project, lane, control) in execution order."""
    return [(project, lane, control) for project in projects for lane in lanes_for(project) for control in CONTROLS]


def watchman_bin(lane):
    return f"/opt/{lane}/bin/watchman"


def result_name(project, lane, control):
    return f"{project}-{lane}-{control}"


def parse_result_name(stem):
    parts = stem.rsplit("-", 2)
    if len(parts) != 3:
        raise ValueError(f"Invalid downstream result name: {stem}")
    return tuple(parts)


def isolation_flags(sockname):
    """Flags that keep a Watchman CLI or daemon inside the container's private state."""
    return [f"--sockname={sockname}", f"--statefile={STATEFILE}", f"--pidfile={PIDFILE}", f"--logfile={DAEMON_LOG}"]


def cli_argv(sockname, *args):
    """Arguments (after the binary) for a Watchman CLI call confined to the container's daemon."""
    return [*isolation_flags(sockname), "--no-spawn", "--no-local", "--no-save-state", "--output-encoding=json", *args]


def succeeded(row):
    """Whether a trace row records a Watchman command that completed without an error."""
    response = row.get("response")
    return (
        bool(row.get("command"))
        and "response" in row
        and not row.get("error")
        and not (isinstance(response, dict) and response.get("error"))
        and row.get("exit_code", 0) == 0
    )


def read_rows(path):
    return [json.loads(line) for line in Path(path).read_text().splitlines()]


def append_row(path, row):
    with open(path, "a") as log:
        log.write(json.dumps(row, default=repr) + "\n")


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(
        description="Print the container runs for PROJECTS, one 'name project lane control' per line."
    )
    parser.add_argument("projects", nargs="*", help=f"any of: {' '.join(PROJECTS)} (default: all)")
    selected = parser.parse_args().projects or PROJECTS
    unknown = sorted(set(selected) - set(PROJECTS))
    if unknown:
        parser.error(f"unknown project: {' '.join(unknown)}")
    for case in cases(selected):
        print(result_name(*case), *case)
