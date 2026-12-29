#!/usr/bin/env python3
"""Check libtest results against the existing profile; retain failed runs too."""

import argparse
import json
import os
import platform
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

from filehash import sha256_file

ROOT = Path(__file__).resolve().parents[1]


def check_results(required, gate, log, status):
    errors = []
    if not required or len(required) != len(set(required)):
        errors.append("required scenarios must be nonempty and unique")
    # With --nocapture, a test's diagnostics may separate its prefix from 'ok'.
    entries = []
    pending = None
    for line in log.splitlines():
        prefix = re.fullmatch(r"test (\w+) \.\.\. (.*)", line)
        if prefix:
            pending, line = prefix.groups()
        if pending and re.fullmatch(r"ok|FAILED|ignored(?:, .*)?", line):
            entries.append((pending, line.split(",", 1)[0]))
            pending = None
    counts = Counter(name for name, _ in entries)
    outcomes = dict(entries)
    for name, count in counts.items():
        if count != 1:
            errors.append(f"duplicate result: {name}")
        if name != gate and name not in required:
            errors.append(f"undeclared scenario: {name}")
    if status:
        errors.append(f"test command exited {status}")
    if outcomes.get(gate) != "ok":
        errors.append("oracle validation gate did not pass")
    if re.search(r"\bPARITY_SKIP\b", log):
        errors.append("unapproved PARITY_SKIP marker")
    results = {name: outcomes.get(name, "UNRUN") for name in required}
    for name, outcome in results.items():
        if outcome != "ok":
            errors.append(f"{name}: {outcome}")
    summaries = re.findall(
        r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;.*$",
        log,
        re.MULTILINE,
    )
    if len(summaries) != 1:
        errors.append("expected exactly one libtest summary")
    else:
        result, passed, failed, ignored = summaries[0]
        if (
            result != "ok"
            or int(failed)
            or int(ignored)
            or int(passed) != sum(outcome == "ok" for _, outcome in entries)
        ):
            errors.append("libtest summary does not establish a complete successful run")
    return results, errors


def input_fingerprints(root):
    paths = subprocess.check_output(
        [
            "git",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "crates",
            "scripts",
            "tests",
            "docs/compatibility-profile.json",
            "docs/upstream-contract",
            ".github/workflows",
        ],
        cwd=root,
    ).split(b"\0")
    return {
        str(Path(path.decode())): sha256_file(root / path.decode())
        for path in sorted(set(paths))
        if path and (root / path.decode()).is_file()
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--root", type=Path, default=ROOT, help="repository root (default: this checkout)")
    parser.add_argument("--status", required=True, type=int)
    parser.add_argument("--target", required=True, choices=["modern", "legacy"])
    parser.add_argument("--oracle", required=True, type=Path)
    parser.add_argument("--rust-bin", required=True, type=Path)
    parser.add_argument("--rustc", required=True, help="version string of the toolchain that ran the command")
    parser.add_argument(
        "--command",
        required=True,
        metavar="COMMAND...",
        help="the executed test command; must be last, everything after it is taken verbatim",
    )
    argv = sys.argv[1:]
    # argparse.REMAINDER stops at a "--" inside the command on newer Pythons, and cargo commands contain one.
    split = argv.index("--command") if "--command" in argv else len(argv)
    command = argv[split + 1 :]
    args = parser.parse_args(argv[:split] + ["--command", ""])
    if not command:
        parser.error("--command requires the executed test command")
    args.command = command
    profile = json.loads((args.root / "docs/compatibility-profile.json").read_text())
    configuration = profile["test_configuration"]
    required = configuration["required_scenarios"]
    results, errors = check_results(required, configuration["gate_test"], args.log.read_text(), args.status)
    report = {
        "target": args.target,
        "source_revision": profile["modern_oracle" if args.target == "modern" else "oracle"]["source_revision"],
        "host": {"os": platform.system(), "architecture": platform.machine()},
        "environment": {
            "python": platform.python_version(),
            "rustc": args.rustc,
        },
        "command": args.command,
        "exit_status": args.status,
        "log": {"path": str(args.log.resolve()), "sha256": sha256_file(args.log)},
        "binaries": {
            name: {"path": str(path.resolve()), "sha256": sha256_file(path)}
            for name, path in [("oracle", args.oracle), ("rust", args.rust_bin)]
        },
        "inputs": input_fingerprints(args.root),
        "results": results,
        "errors": errors,
    }
    receipt = os.environ.get("WATCHMAN_ORACLE_RECEIPT")
    if receipt:
        report["oracle_receipt"] = {"path": str(Path(receipt).resolve()), "sha256": sha256_file(Path(receipt))}
    destination = Path(str(args.log) + ".json")
    destination.write_text(json.dumps(report, indent=2) + "\n")
    passed = sum(outcome == "ok" for outcome in results.values())
    print(f"compatibility parity: {passed}/{len(required)} required scenarios passed; report: {destination}")
    for error in errors:
        print(error)
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
