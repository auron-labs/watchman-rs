#!/usr/bin/env python3
"""Compare real applications against Rust and original Watchman in a disposable Boat VM."""

import argparse
import datetime
import hashlib
import json
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tarfile

ROOT = Path(__file__).resolve().parent.parent
PROJECTS = ("git", "jest", "django", "metro", "mercurial", "unison", "watchman-make", "buck2")


def bundle(destination):
    # An allowlist includes working-tree edits without uploading homes, caches,
    # credentials, Git metadata, or symlinks pointing outside the source tree.
    inputs = [ROOT / p for p in ("Cargo.toml", "Cargo.lock", "crates",
              "docs/compatibility-profile.json", "tests/compatibility-consumers",
              "scripts/run-downstream-boat-remote.sh")]
    files = []
    for item in inputs:
        if any(path.is_symlink() for path in (item, *item.parents) if ROOT in path.parents):
            raise ValueError(f"refusing source symlink: {item.relative_to(ROOT)}")
        for path in sorted(item.rglob("*") if item.is_dir() else [item]):
            relative = path.relative_to(ROOT)
            if any(part in {"target", "node_modules", "__pycache__", ".git"}
                   or part.startswith(".") for part in relative.parts):
                continue
            if path.is_symlink():
                raise ValueError(f"refusing source symlink: {relative}")
            if path.is_file():
                files.append(path)
    manifest = {
        "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT,
                                             text=True).strip(),
        "files": {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest()
                  for p in files},
    }
    (destination / "source.json").write_text(json.dumps(manifest, indent=2) + "\n")
    archive = destination / "inputs.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        for path in files:
            tar.add(path, arcname="watchman-downstream/" + str(path.relative_to(ROOT)),
                    recursive=False)
        tar.add(destination / "source.json", arcname="watchman-downstream/source.json")
    return archive


def created_id(log):
    """Also recover the owned sandbox ID when creation fails before ready."""
    sandbox = None
    ready = False
    for line in log.read_text().splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(event, dict):
            continue
        identifier = event.get("id")
        if isinstance(identifier, str) and re.fullmatch(r"bx_[A-Za-z0-9_-]+", identifier):
            if sandbox and sandbox != identifier:
                raise ValueError("Boat emitted conflicting sandbox IDs; inspect create.jsonl")
            sandbox = identifier
            ready |= event.get("event") == "ready"
    return sandbox, ready


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--projects", nargs="+", choices=PROJECTS, default=list(PROJECTS))
    parser.add_argument("--output", type=Path, default=Path("/tmp") /
                        ("watchman-downstream-" + datetime.datetime.now(datetime.timezone.utc)
                         .strftime("%Y%m%dT%H%M%S%fZ")), help="new results directory")
    parser.add_argument("--bundle-only", action="store_true",
                        help="prepare and inspect the input archive without contacting Boat")
    args = parser.parse_args()
    boat = shutil.which("boat")
    if not args.bundle_only and not boat:
        parser.error("boat is not installed; install it and sign in using https://docs.boat.dev/quickstart")
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    archive = bundle(args.output)
    print(f"Results: {args.output}", flush=True)
    if args.bundle_only:
        print(f"Input archive: {archive}")
        return 0

    def command(arguments, log, timeout, input=None):
        print("boat " + " ".join(arguments), flush=True)
        with (args.output / log).open("w") as output:
            return subprocess.run([boat, "--no-update", *arguments], stdout=output,
                                  stderr=subprocess.STDOUT, timeout=timeout, input=input).returncode

    sandbox = None
    status = 1
    exported = False
    create_log = args.output / "create.jsonl"
    def interrupted(*_):
        raise KeyboardInterrupt()
    signal.signal(signal.SIGTERM, interrupted)
    try:
        try:
            rc = command(["new", "--no-env", "--no-snapshots", "--ttl", "7200", "--json"],
                         "create.jsonl", 600)
        finally:
            if create_log.exists():
                sandbox, ready = created_id(create_log)
        if rc or not sandbox or not ready:
            raise RuntimeError("Boat creation did not become ready; see create.jsonl")
        (args.output / "sandbox-id.txt").write_text(sandbox + "\n")
        if command(["scp", str(archive), f"{sandbox}:/home/user/inputs.tar.gz"], "upload.log", 300):
            raise RuntimeError("input upload failed")
        remote = ("set -eu\nmkdir -p /home/user/watchman-downstream\n"
                  "tar -xzf /home/user/inputs.tar.gz -C /home/user\n"
                  "exec bash /home/user/watchman-downstream/scripts/run-downstream-boat-remote.sh "
                  + " ".join(args.projects) + "\n")
        status = command(["ssh", sandbox, "--", "bash", "-s"], "remote.log", 6600,
                         input=remote.encode())
    except KeyboardInterrupt:
        print("Interrupted; collecting results and deleting the owned sandbox.", file=sys.stderr)
        status = 130
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(str(error), file=sys.stderr)
    finally:
        # Cleanup is bounded, runs after failures, and never uses Boat's 'current'.
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        if sandbox:
            try:
                exported = command(["scp", "--recursive",
                    f"{sandbox}:/home/user/watchman-downstream/results", str(args.output / "results")],
                    "download.log", 180) == 0
            except (OSError, subprocess.TimeoutExpired) as error:
                print(f"Result export failed: {error}", file=sys.stderr)
            try:
                if command(["delete", sandbox, "--yes"], "cleanup.log", 180):
                    print(f"Cleanup failed for {sandbox}; its two-hour TTL remains active.", file=sys.stderr)
                    status = status or 1
            except (OSError, subprocess.TimeoutExpired) as error:
                print(f"Cleanup failed for {sandbox}: {error}; TTL remains active.", file=sys.stderr)
                status = status or 1
        elif create_log.exists():
            print("No sandbox ID was returned. Inspect create.jsonl and boat list for partial creation.",
                  file=sys.stderr)
    summary = args.output / "results/summary.json"
    if exported and summary.exists():
        report = json.loads(summary.read_text())
        for row in report["results"]:
            print(f"{row['project']:10} {row['lane']:6} {row['control']:8} {row['status']}")
        expected = {(p, lane, control) for p in args.projects
                    for lane in (("original_modern", "rust") if p == "metro" else ("original", "rust"))
                    for control in ("positive", "negative")}
        actual = {(r["project"], r["lane"], r["control"]) for r in report["results"]}
        if actual != expected or len(report["results"]) != len(expected):
            print("Downloaded summary is incomplete; see remote.log.", file=sys.stderr)
            status = status or 1
        if any(row["status"] != "pass" for row in report["results"]):
            status = status or 1
        comparisons = report.get("parity", [])
        if len(comparisons) != len(args.projects) or {r["project"] for r in comparisons} != set(args.projects):
            print("Downloaded summary lacks complete application parity comparisons.", file=sys.stderr)
            status = status or 1
        for row in comparisons:
            print(f"{row['project']:10} parity {row['status']} ({row.get('scenarios_compared', 0)} scenarios compared)")
            if row["status"] != "pass" or not row.get("scenarios_compared"):
                status = status or 1
    else:
        print("No complete summary was downloaded; see local logs.", file=sys.stderr)
        status = status or 1
    print(f"Results: {args.output}")
    return status


if __name__ == "__main__":
    sys.exit(main())
