#!/usr/bin/env python3.13
"""Run collection and delivery system verification scenarios against current compiled artifacts."""
import argparse
import os
from pathlib import Path
import subprocess
import sys

DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalogue import REGISTRY, catalogue
from check import ROOT, require
from execution import run_verifier
from checkout import checkout_identity
from system.peers import qualify
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

def system(directory, suite):
    checkout = checkout_identity()
    cases = catalogue(suite)
    report = run_cases(
        directory,
        "system",
        cases,
        {REGISTRY, Path(__file__).resolve()},
        all_features=False,
        suite=suite,
    )
    remaining = []
    remaining.extend(row["id"] for row in report["cases"] if row["state"] != "PASSED")
    try:
        targets, external = qualify(directory, suite, report)
        remaining.extend(external)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        targets = {}
        remaining.append(f"host and independent peer qualification: {error}")
    require(checkout == checkout_identity(), f"Source inputs changed during {suite} qualification")
    report.update(checkout=checkout, component_passed=report["passed"], external=targets)
    report.update(coverage="incomplete" if remaining else "complete", remaining=remaining)
    write_report(directory, report)
    print(
        f"{suite} system: {report['passed']}/{len(cases)} executed cases passed; "
        f"open: {', '.join(remaining) if remaining else 'none'}"
    )
    return int(bool(remaining))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--suite", required=True, choices=("collection", "delivery"))
    args = parser.parse_args()
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    try:
        if args.worker:
            return system(args.worker, args.suite)
        status, _ = run_verifier(Path(__file__).resolve(), f"{args.suite}-system", timeout=WORKER_TIMEOUT + 9600,
                                 worker_args=("--suite", args.suite))
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"{args.suite} system verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
