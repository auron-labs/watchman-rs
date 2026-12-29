#!/usr/bin/env python3
"""Collect per-container results into summary.json and compare Rust against the original daemon."""

import base64
import io
import json
import re
import sys
import zipfile
from pathlib import Path

from contract import ARTIFACT_PREFIX, RESULT_FILE, SCENARIOS, lanes_for, parse_result_name

MEMBER_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]*")
MAX_MEMBER_BYTES = 64 * 1024 * 1024


def extract_artifacts(log, directory):
    """Unpack the evidence archive a container printed on stdout into `directory`."""
    for line in log.splitlines():
        if not line.startswith(ARTIFACT_PREFIX):
            continue
        directory.mkdir(exist_ok=True)
        payload = base64.b64decode(line[len(ARTIFACT_PREFIX) :], validate=True)
        with zipfile.ZipFile(io.BytesIO(payload)) as archive:
            for member in archive.infolist():
                if not MEMBER_NAME.fullmatch(member.filename) or member.file_size > MAX_MEMBER_BYTES:
                    raise ValueError("Invalid artifact entry")
                (directory / member.filename).write_bytes(archive.read(member))


def load_result(results, exit_file):
    project, lane, control = parse_result_name(exit_file.stem)
    directory = results / exit_file.stem
    extract_artifacts(exit_file.with_suffix(".log").read_text(), directory)
    result = directory / RESULT_FILE
    row = (
        json.loads(result.read_text())
        if result.exists()
        else {
            "project": project,
            "lane": lane,
            "control": control,
            "status": "setup failure",
            "error": "No result (timeout, crash, or container startup failure)",
        }
    )
    row["exit_code"] = int(exit_file.read_text())
    if row["exit_code"] != 0 and row["status"] == "pass":
        row["status"] = "setup failure"
    return row


def compare_with_original(row, baseline):
    """Compare a passing Rust row with the original daemon's; updates `row` on divergence."""
    comparison = {"project": row["project"], "baseline": baseline["lane"], "status": "pass"}
    if baseline["status"] != "pass" or row["status"] != "pass":
        failed = baseline if baseline["status"] != "pass" else row
        comparison.update(
            status="baseline failure" if failed is baseline else row["status"],
            error=failed.get("error"),
            first_failed_scenario=failed.get("first_failed_scenario"),
        )
        return comparison
    for count, name in enumerate(SCENARIOS[row["project"]], 1):
        comparison["scenarios_compared"] = count
        if row["scenarios"][name] != baseline["scenarios"][name]:
            comparison.update(
                status="compatibility failure",
                first_divergent_scenario=name,
                original=baseline["scenarios"][name],
                rust=row["scenarios"][name],
            )
            row.update(status="compatibility failure", error=f"Application output differs at {name}")
            break
    return comparison


def summarize(results):
    rows = [load_result(results, exit_file) for exit_file in sorted(results.glob("*.exit"))]
    parity = []
    for row in rows:
        if row["lane"] != "rust" or row["control"] != "positive":
            continue
        baseline = next(
            r
            for r in rows
            if r["project"] == row["project"]
            and r["lane"] == lanes_for(row["project"])[0]
            and r["control"] == "positive"
        )
        if baseline["status"] != "pass" and row["status"] == "compatibility failure":
            row["status"] = "baseline failure"
            row["baseline_error"] = baseline.get("error", baseline["status"])
        parity.append(compare_with_original(row, baseline))
    return {"results": rows, "parity": parity}


def main(argv):
    results = Path(argv[1])
    report = summarize(results)
    (results / "summary.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
    return int(any(row["status"] != "pass" for row in report["results"] + report["parity"]))


if __name__ == "__main__":
    sys.exit(main(sys.argv))
