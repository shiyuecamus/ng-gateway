#!/usr/bin/env python3.13
"""Execute the registered Phase-01 system tests from Cargo's current artifacts."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
from tarfile import TarError

from build_receipt import PROTOCOL_TESTS, SCOPED_BUILD_TIMEOUT_SECONDS
from check import DIRECTORY, PLAN_INVARIANTS, ROOT, exact_keys, require
from check_system_baseline import read_json, registry_cases
from execution import run_recorded, run_verifier
from retired_paths import compile_paths
from rust_cases import WORKER_TIMEOUT, run_cases, write_report

sys.path.insert(0, str(PROTOCOL_TESTS))
from public_release import (
    PACKAGES, REPOSITORY, TAG, VERSION, check_public_crates, check_consumers, public_manifests, publication_commit,
)
from public_sdk_journey import exercise as exercise_public_sdk, package_checksums
from sdk_abi_layout import verify as verify_abi_layout

BASELINE_REGISTRY = DIRECTORY / "system-baseline-cases.json"
CURRENT_REGISTRY = DIRECTORY / "system-current-cases.json"
CONTRACT_REGISTRY = DIRECTORY / "contract-cases.json"
DELIVERY_POLICY = "ng-gateway-sdk/tests/delivery_policy.rs"
INV11_PARSER_WITNESSES = {
    "delivery-policy-canonical-roundtrip": "reply_defaults_extend_stored_policy_without_reducing_ordinary_delivery_capacity",
    "delivery-policy-rejects-retired-input": "obsolete_wire_policies_are_rejected",
}
REQUIRED_CURRENT_CASES = {
    "driver-removal-refuses-unresolved-alias", "driver-removal-keeps-channel-references",
    "control-stale-guard", "control-registry-preserves-occupancy",
    "control-registry-closes-admission", "control-generation-and-poison",
    "control-recovery-occupancy", "control-recovery-completion-budget",
    "control-reconciled-late-completion", "control-recovery-failure-fences-execution",
    "workbook-import-rollback-and-reopen",
    "action-clear-device-and-owner", "topology-clear-parent-scope-and-owner",
    "retired-architecture-commands",
    "mutable-replacement-denies-before-copy", "old-and-new-byte-backings-are-charged",
    "collection-binary-aliases-share-one-backing", "northward-owned-sender-replacement",
    "native-images-refused-before-metadata",
    "application-single-installation",
    "startup-partial-activation-rollback",
    "startup-original-deadline",
    "shutdown-repeated-causes",
    "native-closed-worker-slot-replacement",
    "native-cancelled-supervisor-keeps-join",
    "web-tls-managed-der-owning-reload",
    "iec104-kernel-independent-apci-vectors",
    "iec104-kernel-malformed-apci-refused",
    "app-delete-rollback-cause",
    "native-driver-log-queue-refusal-and-recovery",
    "native-plugin-log-queue-refusal-and-recovery",
    "native-log-queue-replacement-peak",
    "snapshot-fifo-full-reuse",
    "snapshot-fifo-original-budget",
    "snapshot-fifo-cancelled-wait",
    "snapshot-fifo-start-rollback",
    "snapshot-fifo-active-prune",
    "snapshot-fifo-original-deadline",
}


def parser_cases():
    # Keep the selector used by the existing Contracts producer.
    retired_id = "delivery-policy-rejects-retired-input"
    rows = [row for row in read_json(CONTRACT_REGISTRY)["cases"] if row["id"] == retired_id]
    require(len(rows) == 1, "The retired delivery policy case must have one Contracts registration")
    retired = rows[0]
    expected = {"id": retired_id, "package": "ng-gateway-sdk", "target": "delivery_policy",
                "name": INV11_PARSER_WITNESSES[retired_id], "source": DELIVERY_POLICY}
    require(retired == expected, "The shared retired policy selector has changed")
    first = "delivery-policy-canonical-roundtrip"
    return [{**retired, "id": first, "name": INV11_PARSER_WITNESSES[first]}, retired]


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
    """Run preserved P00 cases and additional P01 cases in the same current build."""
    baseline = registry_cases(read_json(BASELINE_REGISTRY))
    current = read_json(CURRENT_REGISTRY)
    require(current["schema_version"] == 1 and current["phase"] == "P01"
            and current["scope"] == "p01_current_rust_behavior",
            "Invalid current system registry identity")
    # Preserve the archival case records and bind current executions to their live source paths.
    source_paths = current.get("baseline_source_paths", {})
    require(isinstance(source_paths, dict)
            and source_paths.keys() <= {case["source"] for case in baseline}
            and all(isinstance(new, str) and new and new != old
                    and not Path(new).is_absolute() and ".." not in Path(new).parts
                    and new == Path(new).as_posix()
                    for old, new in source_paths.items()),
            "Invalid current source path for an archived baseline case")
    coordinates = current.get("baseline_case_coordinates", {})
    require(isinstance(coordinates, dict)
            and coordinates.keys() <= {case["id"] for case in baseline}
            and all(isinstance(place, dict) and place.keys() == {"package", "target", "name"}
                    and all(isinstance(value, str) and value for value in place.values())
                    for place in coordinates.values()),
            "Invalid current Cargo coordinates for an archived baseline case")
    baseline = [{**case, **coordinates.get(case["id"], {}),
                 "source": source_paths.get(case["source"], case["source"])} for case in baseline]
    additions = current["cases"]
    exact_keys((case["id"] for case in additions), REQUIRED_CURRENT_CASES,
               "current system case set")
    cases = [*baseline, *additions, *parser_cases()]
    require(len({case["id"] for case in cases}) == len(cases), "Duplicate system case ID")
    require(len({(case["package"], case["target"], case["name"]) for case in cases}) == len(cases),
            "A Cargo test was registered more than once across the system registries")
    require(all(case["invariant"] in PLAN_INVARIANTS for case in additions),
            "Unknown invariant in current system registry")
    return cases


def invariant_registrations(cases):
    # The supplemental parser cases add no invariant registration.
    return {case["invariant"] for case in cases if "invariant" in case}


def published_sdk(directory, source, sources):
    """Consume the actual immutable public release from the current frozen checkout."""
    index = os.environ.get("NG_GATEWAY_P01_SDK_PUBLIC_INDEX")
    if not index:
        return None, [
            f"Frozen public crates.io {VERSION} archives and four matching checksums",
            f"Public {REPOSITORY}:{TAG} index and both Linux manifests (NG_GATEWAY_P01_SDK_PUBLIC_INDEX)",
            "Anonymous empty-cache southward and northward installation, same SQLite restart and rollback on both Linux hosts",
        ]
    try:
        commit = publication_commit()
        build_target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
        package_override = os.environ.get("NG_GATEWAY_P01_SDK_PACKAGES")
        packages = Path(package_override or build_target / "package").resolve()
        try:
            checksums = package_checksums(packages, commit, sources)
        except (OSError, KeyError, TypeError, ValueError, TarError):
            if package_override:
                raise
            command = ["cargo", "package", "--locked", "--registry", "crates-io", "--target-dir", str(build_target),
                       *(token for package in PACKAGES for token in ("-p", package))]
            status, _ = run_recorded(command, directory / "frozen-sdk-packages", timeout=SCOPED_BUILD_TIMEOUT_SECONDS)
            require(status == 0, f"Frozen SDK archive preparation failed (Cargo exit {status})")
            checksums = package_checksums(packages, commit, sources)
        crates = [{"name": name, "version": VERSION, "sha256": value} for name, value in checksums.items()]
        check_public_crates(crates)
        children, manifests, blobs, authorization = public_manifests(index, commit)
        peer_path = os.environ.get("NG_GATEWAY_P01_MODBUS_REFERENCE_PEER")
        require(peer_path, "Set NG_GATEWAY_P01_MODBUS_REFERENCE_PEER to the independent libmodbus 3.2.0 executable")
        peer = Path(peer_path).resolve(strict=True)
        require(peer.is_file() and os.access(peer, os.X_OK), "The independent Modbus peer is not executable")
        consumers = exercise_public_sdk(peer, checksums, index, children, manifests, blobs, authorization)
        check_consumers(consumers, index, children)
        require(commit == publication_commit() and checksums == package_checksums(packages, commit, sources),
                "Frozen release inputs changed during the public SDK journey")
        return {
            "source_sha256": source, "source_commit": commit, "crates": crates, "consumers": consumers,
            "image": {"repository": REPOSITORY, "index_digest": index, "manifests": children},
        }, []
    except (AssertionError, OSError, KeyError, TypeError, ValueError, TarError, subprocess.SubprocessError) as error:
        return None, [f"Public SDK qualification for {REPOSITORY}:{TAG}: {error or type(error).__name__}"]


def worker(directory):
    """Run both registries and retain the remaining phase coverage."""
    cases = registered_cases()
    report = run_cases(directory, "system", cases,
                       {BASELINE_REGISTRY, CURRENT_REGISTRY, CONTRACT_REGISTRY,
                        Path(__file__).resolve()})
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
    publication, release_needed = published_sdk(directory, report["build"]["source_sha256"],
                                                report["inputs_sha256"])
    if publication is not None:
        report["publication"] = publication
    if release_needed:
        report["publication_remaining"] = release_needed
    missing_invariants = sorted(PLAN_INVARIANTS - invariant_registrations(cases))
    complete = (report["passed"] == len(cases) and not report["missing_source_scenarios"]
                and not missing_invariants and "native_abi_layout" in report and publication is not None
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
    """Refuse to close the system gate while required phase coverage is incomplete."""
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
