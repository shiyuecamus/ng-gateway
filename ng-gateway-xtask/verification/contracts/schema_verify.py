#!/usr/bin/env python3.13
"""Verify the current SQLite boot, physical durability, and repository query plans."""
import argparse
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from check import DIRECTORY, RUN_SCOPES, require
from system.baseline import read_json
from execution import run_verifier
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

REGISTRY = DIRECTORY / "contracts/schema-cases.json"
REQUIRED = {
    "fresh-installation", "file-integrity-and-reopen", "legacy-database-rejected",
    "foreign-view-rejected", "catalog-drift-rejected", "compatible-build-reopen",
    "durability-physical-pool", "unresolved-fixed-query-plan", "history-cursor-and-owner-scope",
}


def worker(directory):
    """Execute each committed schema obligation through its actual Rust test target."""
    registry = read_json(REGISTRY)
    require(registry["schema_version"] == 1 and registry["phase"] == "P01"
            and registry["scope"] == RUN_SCOPES["schema"],
            "Invalid schema case registry")
    cases = registry["cases"]
    require({case["id"] for case in cases} == REQUIRED and len(cases) == len(REQUIRED),
            "Schema case registry omits or repeats a required obligation")
    report = run_cases(directory, "schema", cases, {REGISTRY, Path(__file__).resolve()})
    complete = report["passed"] == len(cases) and not report["missing_source_scenarios"]
    report.update(scope=registry["scope"], coverage="complete" if complete else "incomplete")
    write_report(directory, report)
    print(f"SQLite verification executed {report['passed']} of {len(cases)} registered cases")
    require(report["passed"] == len(cases), "Required SQLite verification did not pass")
    require(not report["missing_source_scenarios"], "Missing SQLite source item scenarios")


def main():
    """Return the actual outcome of the registered SQLite cases."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        if args.worker:
            worker(args.worker)
            return 0
        status, receipt = run_verifier(Path(__file__).resolve(), "schema", timeout=WORKER_TIMEOUT)
        if receipt is not None:
            print(f"Schema receipts: {receipt}")
        return status
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Schema verification failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
