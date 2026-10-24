#!/usr/bin/env python3
"""Check libtest results against the existing profile; retain failed runs too."""

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def check_results(required, log, status):
    errors = []
    if not required or len(required) != len(set(required)):
        errors.append("required scenarios must be nonempty and unique")
    # With --nocapture, a test's diagnostics may separate its prefix from 'ok'.
    # Restrict collection to libtest's test prefix and final status line.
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
        if name.startswith("cpp_and_rust_") and name not in required:
            errors.append(f"undeclared scenario: {name}")
    if status:
        errors.append(f"test command exited {status}")
    if outcomes.get("compatibility_profile_gate") != "ok":
        errors.append("oracle validation gate did not pass")
    if re.search(r"\bPARITY_SKIP\b", log):
        errors.append("unapproved PARITY_SKIP marker")
    results = {name: outcomes.get(name, "UNRUN") for name in required}
    for name, outcome in results.items():
        if outcome != "ok":
            errors.append(f"{name}: {outcome}")
    summaries = re.findall(
        r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;.*$",
        log, re.MULTILINE,
    )
    if len(summaries) != 1:
        errors.append("expected exactly one libtest summary")
    else:
        result, passed, failed, ignored = summaries[0]
        if (result != "ok" or int(failed) or int(ignored)
                or int(passed) != sum(outcome == "ok" for _, outcome in entries)):
            errors.append("libtest summary does not establish a complete successful run")
    return results, errors


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def input_fingerprints(root):
    paths = subprocess.check_output([
        "git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--",
        "Cargo.toml", "Cargo.lock", "crates", "scripts", "tests",
        "docs/compatibility-profile.json", "docs/upstream-contract", ".github/workflows",
    ], cwd=root).split(b"\0")
    return {str(Path(path.decode())): sha256(root / path.decode())
            for path in sorted(set(paths)) if path and (root / path.decode()).is_file()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--status", required=True, type=int)
    parser.add_argument("--target", required=True, choices=["modern", "legacy"])
    parser.add_argument("--oracle", required=True, type=Path)
    parser.add_argument("--rust-bin", required=True, type=Path)
    parser.add_argument("--command", required=True, nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if not args.command:
        parser.error("--command requires the executed test command")
    profile = json.loads((ROOT / "docs/compatibility-profile.json").read_text())
    required = profile["test_configuration"]["required_scenarios"]
    results, errors = check_results(required, args.log.read_text(), args.status)
    report = {
        "target": args.target,
        "source_revision": profile["modern_oracle" if args.target == "modern" else "oracle"]["source_revision"],
        "host": {"os": platform.system(), "architecture": platform.machine()},
        "environment": {
            "python": platform.python_version(),
            "rustc": subprocess.check_output(["rustc", "--version"], text=True, timeout=30).strip(),
        },
        "command": args.command,
        "exit_status": args.status,
        "log": {"path": str(args.log.resolve()), "sha256": sha256(args.log)},
        "binaries": {name: {"path": str(path.resolve()), "sha256": sha256(path)}
                     for name, path in [("oracle", args.oracle), ("rust", args.rust_bin)]},
        "inputs": input_fingerprints(ROOT),
        "results": results,
        "errors": errors,
    }
    receipt = os.environ.get("WATCHMAN_ORACLE_RECEIPT")
    if receipt:
        report["oracle_receipt"] = {"path": str(Path(receipt).resolve()), "sha256": sha256(Path(receipt))}
    destination = Path(str(args.log) + ".json")
    destination.write_text(json.dumps(report, indent=2) + "\n")
    passed = sum(outcome == "ok" for outcome in results.values())
    print(f"compatibility parity: {passed}/{len(required)} required scenarios passed; report: {destination}")
    for error in errors:
        print(error)
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
