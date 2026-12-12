#!/usr/bin/env python3.13
"""Run Phase-06 system verification scenarios against current compiled artifacts."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from check import ROOT, require, unique_object
from execution import run_verifier
from performance.phase_matrix import checkout_identity
from system.phase_peers import qualify
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

CASES = DIRECTORY / "phase-six-cases.json"
PLAN = ROOT / "docs/architecture-refactor/phases/phase-06-delivery-and-encoding.md"
REQUIRED = {
    "compiled-routing-and-batch",
    "latest-delivery-fair-retry",
    "d2-borrowed-view-and-codec",
    "four-northward-plugins",
    "ws-observation-and-auth-projection",
    "ws-contract-and-ui-fencing",
}


def system(directory):
    checkout = checkout_identity()
    registry = json.loads(CASES.read_bytes(), object_pairs_hook=unique_object)
    require(
        set(registry) == REQUIRED,
        "Phase-06 system scenario groups differ from registered obligations",
    )
    by_target = {}
    for group, entries in registry.items():
        for case in entries:
            key = (case["package"], case["target"], case["name"])
            existing = by_target.get(key)
            if existing is None:
                by_target[key] = {
                    **case,
                    "groups": [group],
                    "id": f"{case['package']}-{case['name'].split('::')[-1].replace('_', '-')}",
                }
            else:
                require(
                    existing["source"] == case["source"] and group not in existing["groups"],
                    f"Conflicting or duplicated obligation for {key}",
                )
                existing["groups"].append(group)
    cases = list(by_target.values())
    require(
        cases and len({row["id"] for row in cases}) == len(cases),
        "Empty or ambiguous Phase-06 cases",
    )
    report = run_cases(
        directory,
        "system",
        cases,
        {CASES, PLAN, Path(__file__).resolve()},
        all_features=False,
        phase="P06",
    )
    remaining = [name for name, entries in registry.items() if not entries]
    remaining.extend(row["id"] for row in report["cases"] if row["state"] != "PASSED")
    try:
        targets, external = qualify(directory, "P06", report)
        remaining.extend(external)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        targets = {}
        remaining.append(f"host and independent peer qualification: {error}")
    require(checkout == checkout_identity(), "Source inputs changed during P06 qualification")
    report.update(checkout=checkout, component_passed=report["passed"], external=targets)
    report.update(coverage="incomplete" if remaining else "complete", remaining=remaining)
    write_report(directory, report)
    print(
        f"Phase-06 system: {report['passed']}/{len(cases)} executed cases passed; "
        f"open: {', '.join(remaining) if remaining else 'none'}"
    )
    return int(bool(remaining))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    try:
        if args.worker:
            return system(args.worker)
        status, _ = run_verifier(
            Path(__file__).resolve(),
            "phase-six-system",
            timeout=WORKER_TIMEOUT + 9600,
        )
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"Phase-06 system verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
