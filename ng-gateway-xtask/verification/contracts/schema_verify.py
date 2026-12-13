#!/usr/bin/env python3.13
"""Verify the current SQLite boot, physical durability, and repository query plans."""
import argparse
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from check import RUN_SCOPES, require
from catalogue import REGISTRY, catalogue
from execution import run_verifier
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

def worker(directory):
    """Execute each committed schema obligation through its actual Rust test target."""
    cases = catalogue("schema")
    report = run_cases(directory, "schema", cases, {REGISTRY, Path(__file__).resolve()})
    complete = report["passed"] == len(cases) and not report["missing_source_scenarios"]
    report.update(scope=RUN_SCOPES["schema"], coverage="complete" if complete else "incomplete")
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
