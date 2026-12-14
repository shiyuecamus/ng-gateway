#!/usr/bin/env python3.13
"""Verify the current SQLite boot, physical durability, and repository query plans."""
import argparse
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalogue import RUN_SCOPES
from evidence import evaluate, require
from catalogue import REGISTRY, catalogue
from execution import run_verifier
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

def worker(directory):
    """Execute each committed schema obligation through its actual Rust test target."""
    cases = catalogue("schema")
    report = run_cases(directory, "schema", cases, {REGISTRY, Path(__file__).resolve()})
    report.update(scope=RUN_SCOPES["schema"], **evaluate("suite", suite="schema", report=report))
    write_report(directory, report)
    print(f"SQLite verification executed {report['passed']} of {len(cases)} registered cases")
    require(report["coverage"] == "complete", f"Incomplete SQLite cases: {report['remaining']}")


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
