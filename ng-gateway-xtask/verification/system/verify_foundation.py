#!/usr/bin/env python3.13
"""Execute the registered foundation system tests from Cargo's current artifacts."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import PROTOCOL_TESTS
from check import DIRECTORY, PLAN_INVARIANTS, exact_keys, require
from catalogue import REGISTRY, catalogue
from execution import run_verifier
from architecture.retired_paths import compile_paths
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

sys.path.append(str(PROTOCOL_TESTS))
def verify_abi_layout(events, directory):
    """Recompile both ABI readers against precisely the supplied Cargo artifacts."""
    tool = os.environ.get("NG_GATEWAY_VERIFIER")
    cmd = [tool] if tool else ["cargo", "xtask"]
    output = subprocess.check_output([*cmd, "verify", "abi", "--events", str(events.resolve(strict=True))],
                                     cwd=DIRECTORY.parents[1], timeout=240)
    return json.loads(output)

INV11_PARSER_WITNESSES = {
    "delivery-policy-canonical-roundtrip": "reply_defaults_extend_stored_policy_without_reducing_ordinary_delivery_capacity",
    "delivery-policy-rejects-retired-input": "obsolete_wire_policies_are_rejected",
}
def selected_path_witnesses(rows):
    # Preserve each actual run without claiming the complete invariant.
    observed = [row for row in rows if row["id"] in INV11_PARSER_WITNESSES]
    exact_keys((row["id"] for row in observed), set(INV11_PARSER_WITNESSES), "public path parser witnesses")
    require(len({(row["artifact"], row["artifact_sha256"]) for row in observed}) == 1,
            "Public path parser witnesses use different SDK test units")
    return {
        "scope": "current_sdk_delivery_policy_parser",
        "cases": [{key: row[key] for key in ("id", "name", "state", "artifact", "artifact_sha256")}
                  for row in observed],
    }


def registered_cases():
    cases = catalogue("foundation")
    require(invariant_registrations(cases) == PLAN_INVARIANTS, "Incomplete foundation invariant coverage")
    for row in cases:
        if row["id"] in INV11_PARSER_WITNESSES:
            require(row["name"] == INV11_PARSER_WITNESSES[row["id"]]
                    and row["package"] == "ng-gateway-sdk" and row["target"] == "delivery_policy",
                    "Unexpected SDK policy parser target")
    return cases


def invariant_registrations(cases):
    # The supplemental parser cases add no invariant registration.
    return {case["invariant"] for case in cases if "invariant" in case}


def worker(directory):
    """Run both registries and retain the remaining suite coverage."""
    cases = registered_cases()
    report = run_cases(directory, "system", cases,
                       {REGISTRY, Path(__file__).resolve()})
    layout = directory / "sdk-abi"
    layout.mkdir()
    try:
        report["native_abi_layout"] = verify_abi_layout(directory / "cargo-artifacts.stdout", layout)
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        report["native_abi_remaining"] = [f"Current Release C and Rust layouts: {error}"]
    try:
        target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
        report["retired_paths"] = compile_paths(directory / "cargo-artifacts.stdout", target)
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        report["retired_paths_remaining"] = [f"Current Release external paths: {error}"]
    missing_invariants = sorted(PLAN_INVARIANTS - invariant_registrations(cases))
    complete = (report["passed"] == len(cases) and not report["missing_source_scenarios"]
                and not missing_invariants and "native_abi_layout" in report
                and "retired_paths" in report)
    report.update(
        scope="current_registered_baseline_cases",
        coverage="complete" if complete else "incomplete",
        invariants_outside_registry=missing_invariants,
        inv11_selected_path_witnesses=selected_path_witnesses(report["cases"]),
    )
    write_report(directory, report)
    print(f"System verification executed {report['passed']} of {len(cases)} registered cases")
    require(report["passed"] == len(cases), "Registered system cases failed or did not execute")
    require(not report["missing_source_scenarios"], "Missing system source item scenarios")
    return 0 if complete else 1


def main():
    """Refuse to close the system gate while required suite coverage is incomplete."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        if args.worker:
            return worker(args.worker)
        status, receipt = run_verifier(Path(__file__).resolve(), "system", timeout=WORKER_TIMEOUT)
        if receipt is not None:
            print(f"System receipts: {receipt}")
        return status
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"System verification failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
