#!/usr/bin/env python3.13
"""Check actual existing wire behavior while the explicit P01 contracts are being built."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import build_events
from check import DIRECTORY, ROOT, digest, require, unique_object
from system.baseline import read_json
from execution import run_recorded, run_verifier, save
from contracts.page_contract_codegen import qualification_inputs, qualify
from rust_cases import WORKER_TIMEOUT, run_cases, write_report
from contracts.sort_ownership import FIXTURE as SORT_INPUTS, qualify as qualify_sort_ownership

REGISTRY = DIRECTORY / "contracts/contract-cases.json"
OPCUA_COMPILE = "opcua-macro-compile"
OPCUA_SOURCES = ROOT / "ng-gateway-southward/opcua/tests/macro_contract_compile"
OPCUA_CASES = {
    OPCUA_SOURCES / "ignored_metadata_and_thirty_two.rs": 0,
    OPCUA_SOURCES / "thirty_three_optional.rs": 1,
}
OPCUA_OPTIONAL_LIMIT = "OPC UA Binary structures support at most 32 optional fields"
REQUIRED = {
    "alarm-commit-original-identity",
    "lifecycle-directional-roots",
    "channel-update-directional-roots", "device-update-directional-roots", "point-update-directional-roots",
    "channel-update-explicit-period-sqlite", "topology-update-nullable-sqlite",
    "auth-login-directional-roots", "auth-password-directional-roots", "auth-ticket-directional-roots", "auth-profile-directional-roots", "auth-identity-actual-gateway",
    "http-error-wire", "native-network-admission-wire", "wide-revision-decimals",
    "delivery-policy-rejects-retired-input", "app-delete-rollback-cause", "app-delete-rollback-wire",
    "engineering-catalog-provenance-source", "engineering-catalog-trigger-source",
    "engineering-namespace-identity", "control-null-and-optional-fields",
    "control-retained-decimal-response", "sqlite-http-error-categories", "control-operation-response",
    "control-history-directional-roots", "control-history-receiving",
    "control-detail-directional-roots", "control-cancel-directional-roots", "control-reconcile-directional-roots",
    "certificate-directional-roots", "certificate-borrowed-wire", "ws-monitor-directional-roots",
    "ws-metrics-directional-roots", "network-directional-roots",
    "engineering-capture-directional-roots", "engineering-commit-directional-roots",
    "engineering-preview-directional-roots", "engineering-browse-directional-roots", "engineering-compare-directional-roots",
        "engineering-mapping-directional-roots", "engineering-publication-directional-roots",
        "engineering-publish-directional-roots", "engineering-contract-directional-roots",
    "system-logs-directional-roots", "system-log-cleanup-directional-roots",
    "system-log-download-directional-roots", "system-log-download-archive",
    "action-sort-order", "point-sort-order",
    "role-page-defaults", "role-page-bounds", "role-page-sqlite-projection", "role-page-directional-roots",
    "role-page-actual-gateway", "user-page-directional-roots", "user-page-actual-gateway",
    "app-sub-page-directional-roots", "app-sub-page-sqlite-projection", "app-sub-page-actual-gateway",
    "device-directory-bounded-sqlite",
    "app-sub-write-missing-actual-gateway", "app-sub-create-directional-roots",
    "app-sub-patch-directional-roots", "app-sub-patch-native-json", "app-sub-patch-durable-routing",
    "point-create-directional-roots", "point-detail-directional-roots", "point-list-directional-roots",
    "action-create-directional-roots", "action-update-directional-roots", "action-detail-directional-roots", "action-list-directional-roots",
    "channel-detail-directional-roots",
    "channel-list-directional-roots",
    "channel-create-directional-roots", "device-create-directional-roots", "device-detail-directional-roots", "device-list-directional-roots", "device-directory-directional-roots",
    "point-page-directional-roots", "point-page-sqlite-filters", "point-page-sqlite-read-snapshot", "point-page-actual-gateway",
    "device-page-directional-roots", "device-page-sqlite-filters", "device-page-actual-gateway",
    "driver-page-directional-roots", "plugin-page-directional-roots",
    "driver-page-sqlite-filters", "plugin-page-sqlite-filters", "artifact-pages-actual-gateway",
    "action-page-directional-roots", "action-page-actual-gateway",
    "channel-page-directional-roots", "app-page-directional-roots", "channel-app-pages-actual-gateway",
    "channel-page-sqlite-filters", "app-page-sqlite-filters",
    "app-delete-directional-roots", "app-delete-actual-gateway", "quota-journal-actual-gateway",
    "app-queue-change-directional-roots", "app-queue-change-actual-gateway",
    "typed-sample-wide-integers", "wide-integer-driver-codec", "original-scalar-budget",
}


def opcua_release_units(events, target):
    """Select the actual proc macro and type library used by the locked Cargo graph."""
    entries = build_events(events)
    units = {}
    for name, package, kind, extensions in [
        ("opcua_macros", "async-opcua-macros", ["proc-macro"], {".so", ".dylib", ".dll"}),
        ("opcua_types", "async-opcua-types", ["lib"], {".rlib"}),
    ]:
        manifest = ROOT / "third-party" / package / "Cargo.toml"
        matches = {Path(file).resolve(strict=True) for row in entries
                   if row["reason"] == "compiler-artifact"
                   and row["manifest_path"] == str(manifest)
                   and row["target"]["name"] == name and row["target"]["kind"] == kind
                   and not row["profile"]["test"]
                   for file in row["filenames"] if Path(file).suffix in extensions}
        require(len(matches) == 1, f"Expected one actual OPC UA Cargo artifact for {name}")
        artifact, = matches
        require(artifact.is_file() and artifact.parent == target / "release" / "deps",
                f"OPC UA compile artifact escaped the selected Release target: {artifact}")
        units[name] = artifact
    return units


def opcua_compile_command(source, units, output):
    """Compile an exact fixture against the Cargo-selected macro and binary types."""
    deps = units["opcua_types"].parent
    return ["rustc", "--edition=2021", "--crate-name", source.stem, "--crate-type=lib",
            "--emit=metadata", "--error-format=json", "-D", "warnings",
            "-L", f"dependency={deps}",
            *(arg for name, artifact in units.items() for arg in ("--extern", f"{name}={artifact}")),
            str(source), "-o", str(output / f"{source.stem}.rmeta")]


def opcua_compile_evidence(directory, output, events, units, inputs):
    """Recompute both compile outcomes from receipts and the raw Rust diagnostics."""
    cases = []
    for source, expected in OPCUA_CASES.items():
        name = source.stem
        relative = source.relative_to(ROOT).as_posix()
        source_bytes = source.read_bytes()
        source_sha = digest(source)
        require(inputs.get(relative) == source_sha, f"OPC UA compile source changed: {relative}")
        terminal = read_json(output(f"{name}.json"))
        stdout, stderr = output(f"{name}.stdout"), output(f"{name}.stderr")
        require(terminal == {"argv": opcua_compile_command(source, units, directory), "exit_code": expected,
                             "stdout_sha256": digest(stdout), "stderr_sha256": digest(stderr)},
                f"Wrong OPC UA compiler command or terminal outcome: {name}")
        diagnostics = [json.loads(line, object_pairs_hook=unique_object)
                       for line in stderr.read_bytes().splitlines()]
        errors = [row for row in diagnostics if row["level"] == "error"
                  and not row["message"].startswith("aborting due to ")]
        case = {"source": relative, "source_sha256": source_sha, "exit_code": expected,
                "diagnostics": [error["message"] for error in errors]}
        if expected == 0:
            require(not errors, f"The 32 optional wire fields did not compile: {stderr}")
            metadata = output(f"{name}.rmeta")
            require(metadata.stat().st_size > 0, "Missing OPC UA positive compile output")
            case["metadata_sha256"] = digest(metadata)
        else:
            require(errors and all(error["message"] == OPCUA_OPTIONAL_LIMIT and error["code"] is None
                                   and any(span["is_primary"] and Path(span["file_name"]) == source
                                           and source_bytes[span["byte_start"]:span["byte_end"]] == b"field_32"
                                           for span in error["spans"]) for error in errors),
                    f"The 33rd optional wire field did not produce its exact diagnostic: {stderr}")
        cases.append(case)
    return {"state": "PASSED", "cargo_events_sha256": digest(events), "cases": cases,
            "artifacts_sha256": {str(path): digest(path) for path in units.values()}}


def qualify_opcua_compile(directory, events, target, inputs):
    """Run both OPC UA source cases without rebuilding already selected Cargo dependencies."""
    directory.mkdir()
    units = opcua_release_units(events, target)
    artifacts = {str(path): digest(path) for path in units.values()}
    event_sha = digest(events)
    for source in OPCUA_CASES:
        require(inputs.get(source.relative_to(ROOT).as_posix()) == digest(source),
                f"OPC UA fixture drift before compilation: {source}")
        log = directory / source.stem
        argv = opcua_compile_command(source, units, directory)
        status, stdout = run_recorded(argv, log, timeout=60)
        save(log.with_suffix(".json"), {"argv": argv, "exit_code": status,
                                        "stdout_sha256": digest(stdout),
                                        "stderr_sha256": digest(log.with_suffix(".stderr"))})
        if OPCUA_CASES[source]:
            require(not (directory / f"{source.stem}.rmeta").exists(),
                    f"The rejected OPC UA fixture emitted metadata: {source}")
    report = opcua_compile_evidence(directory, directory.joinpath, events, units, inputs)
    require(report["artifacts_sha256"] == artifacts and report["cargo_events_sha256"] == event_sha,
            "OPC UA Cargo artifacts changed during compilation")
    save(directory / "report.json", report)
    return report


# Map registered wire cases to the obligations they exercise within the current scope.
CONTRACT_CASE_OBLIGATIONS = {
    "CT001": (
        "auth-identity-actual-gateway",
        "app-delete-actual-gateway", "channel-app-pages-actual-gateway", "user-page-actual-gateway",
    ),
    "CT002": (
        "action-page-actual-gateway", "action-sort-order", "app-page-sqlite-filters",
        "app-sub-page-actual-gateway", "app-sub-page-sqlite-projection", "device-directory-bounded-sqlite",
        "artifact-pages-actual-gateway", "channel-app-pages-actual-gateway",
        "channel-page-sqlite-filters", "control-history-directional-roots",
        "control-history-receiving", "device-page-actual-gateway", "device-page-sqlite-filters",
        "driver-page-sqlite-filters", "plugin-page-sqlite-filters", "point-page-actual-gateway",
        "point-page-sqlite-filters", "point-page-sqlite-read-snapshot", "point-sort-order", "role-page-actual-gateway",
        "role-page-bounds", "role-page-defaults", "role-page-sqlite-projection",
        "user-page-actual-gateway",
    ),
    "CT003": (
        "app-sub-patch-directional-roots", "app-sub-patch-durable-routing",
        "app-sub-patch-native-json", "channel-update-explicit-period-sqlite", "topology-update-nullable-sqlite",
    ),
    "CT005": (
        "app-delete-rollback-cause", "app-delete-rollback-wire", "engineering-catalog-provenance-source",
        "engineering-catalog-trigger-source", "native-network-admission-wire",
    ),
    "CT006": (
        "auth-identity-actual-gateway", "app-sub-write-missing-actual-gateway",
        "app-delete-actual-gateway", "app-delete-rollback-wire", "control-history-receiving", "control-operation-response",
        "http-error-wire", "native-network-admission-wire", "quota-journal-actual-gateway",
        "sqlite-http-error-categories",
    ),
    "CT007": (
        "lifecycle-directional-roots",
        "action-create-directional-roots", "action-update-directional-roots",
        "action-detail-directional-roots", "action-list-directional-roots",
        "channel-detail-directional-roots", "channel-list-directional-roots",
        "channel-create-directional-roots", "device-create-directional-roots", "device-detail-directional-roots", "device-list-directional-roots", "device-directory-directional-roots",
        "point-create-directional-roots", "point-detail-directional-roots", "point-list-directional-roots",
        "auth-login-directional-roots", "auth-password-directional-roots", "auth-ticket-directional-roots", "auth-profile-directional-roots",
        "action-page-directional-roots", "app-delete-directional-roots",
        "app-queue-change-directional-roots",
        "app-page-directional-roots", "app-sub-page-directional-roots",
        "app-sub-create-directional-roots", "app-sub-patch-directional-roots", "channel-page-directional-roots",
        "control-detail-directional-roots", "control-cancel-directional-roots", "control-reconcile-directional-roots",
        "control-history-directional-roots", "device-page-directional-roots",
        "driver-page-directional-roots", "plugin-page-directional-roots",
        "point-page-directional-roots", "role-page-directional-roots",
        "channel-update-directional-roots", "device-update-directional-roots", "point-update-directional-roots",
        "certificate-directional-roots", "certificate-borrowed-wire", "ws-monitor-directional-roots",
        "ws-metrics-directional-roots", "network-directional-roots",
        "engineering-capture-directional-roots", "engineering-commit-directional-roots",
        "engineering-preview-directional-roots", "engineering-browse-directional-roots", "engineering-compare-directional-roots",
        "engineering-mapping-directional-roots", "engineering-publication-directional-roots",
        "engineering-publish-directional-roots", "engineering-contract-directional-roots",
        "system-logs-directional-roots", "system-log-cleanup-directional-roots",
        "system-log-download-directional-roots", "system-log-download-archive",
        "user-page-directional-roots",
    ),
    "CT008": (
        "lifecycle-directional-roots",
        "auth-login-directional-roots", "auth-password-directional-roots", "auth-ticket-directional-roots",
        "auth-profile-directional-roots", "auth-identity-actual-gateway",
        "app-delete-actual-gateway", "app-queue-change-actual-gateway",
        "channel-update-directional-roots", "control-history-directional-roots",
        "control-detail-directional-roots", "control-cancel-directional-roots", "control-reconcile-directional-roots",
        "control-history-receiving", "control-null-and-optional-fields",
        "control-retained-decimal-response", "typed-sample-wide-integers",
        "system-logs-directional-roots", "system-log-cleanup-directional-roots",
        "user-page-actual-gateway", "wide-integer-driver-codec", "wide-revision-decimals",
        "ws-monitor-directional-roots", "ws-metrics-directional-roots", "network-directional-roots",
        "engineering-capture-directional-roots", "engineering-commit-directional-roots",
        "engineering-preview-directional-roots", "engineering-browse-directional-roots", "engineering-compare-directional-roots",
        "engineering-mapping-directional-roots", "engineering-publication-directional-roots",
        "engineering-publish-directional-roots", "engineering-contract-directional-roots",
    ),
}

REQUIRED_DIRECTIONAL_ROOTS = {
    "channel-list",
    "channel-detail",
    "lifecycle",
    "action-create", "action-update", "action-detail", "action-list",
    "channel-create",
    "device-create", "device-detail", "device-list", "device-directory",
    "point-create", "point-detail", "point-list",
    "app-sub-create",
    "auth-login", "auth-password", "auth-ticket", "auth-profile",
    "control-history", "control-detail", "control-cancel", "control-reconcile",
    "engineering-browse", "engineering-capture", "engineering-compare",
    "engineering-preview", "engineering-commit", "engineering-publication",
    "engineering-mapping", "engineering-publish", "engineering-contract",
    "channel-update", "device-update", "point-update",
    "system-logs", "system-log-cleanup", "system-log-download",
    "network", "certificate", "ws-monitor", "ws-metrics",
}


def worker(directory):
    """Run the committed Rust and HTTP adapter contract cases."""
    registry = read_json(REGISTRY)
    require(registry["schema_version"] == 1 and registry["phase"] == "P01"
            and registry["scope"] == "current_wire_contracts",
            "Invalid wire-contract registry")
    cases = registry["cases"]
    recorded = {case["id"] for case in cases}
    require(recorded == REQUIRED and len(cases) == len(recorded),
            f"Wire-contract case registry differs from required obligations: "
            f"missing={sorted(REQUIRED - recorded)}, unexpected={sorted(recorded - REQUIRED)}, "
            f"duplicates={len(cases) - len(recorded)}")
    require(all(ids and set(ids) <= recorded for ids in CONTRACT_CASE_OBLIGATIONS.values()),
            "A contract obligation references an unregistered case")
    required_inputs = {REGISTRY, Path(__file__).resolve(), SORT_INPUTS / "expected.json",
                       *(SORT_INPUTS / name for name in ("pure.rs", "legacy.rs", "orphan.rs")),
                       *OPCUA_CASES}
    required_inputs.update(qualification_inputs())
    report = run_cases(directory, "contracts", cases, required_inputs,
                       all_features=False)
    report.update(
        scope=registry["scope"], coverage="incomplete",
        case_obligations=CONTRACT_CASE_OBLIGATIONS,
        remaining=["Directional Schema and TypeScript generation did not finish"],
    )
    try:
        events = directory / "cargo-artifacts.stdout"
        report["sort_ownership"] = qualify_sort_ownership(directory / "sort-ownership", events)
        target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
        report["opcua_macro_compile"] = qualify_opcua_compile(
            directory / OPCUA_COMPILE, events, target, report["inputs_sha256"],
        )
        if report["passed"] == len(cases) and not report["missing_source_scenarios"]:
            types = directory / "schema-typescript"
            observed = qualify(types, report["cases"])
            require(all(report["inputs_sha256"].get(path) == sha for path, sha in observed["inputs_sha256"].items()),
                    "Directional contract generation used different inputs from the Rust case run")
            report["schema_codegen"] = {"state": observed["state"], "roots": observed["roots"],
                                        "report_sha256": digest(types / "report.json")}
            missing = sorted(REQUIRED_DIRECTIONAL_ROOTS - set(observed["roots"]))
            report["remaining"] = [f"Missing directional wire root: {name}" for name in missing]
            if observed["state"] == "PASSED" and not missing:
                report["coverage"] = "complete"
    finally:
        write_report(directory, report)
    print(f"Contract verification executed {report['passed']} of {len(cases)} registered cases")
    require(report["passed"] == len(cases), "Required wire-contract case did not pass")
    require(not report["missing_source_scenarios"], "Missing wire source item scenarios")
    return 0 if report["coverage"] == "complete" else 1


def main():
    """Keep final contract verification open until the generated wire surfaces are available."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        if args.worker:
            return worker(args.worker)
        status, receipt = run_verifier(Path(__file__).resolve(), "contracts", timeout=WORKER_TIMEOUT)
        if receipt is not None:
            print(f"Contract receipts: {receipt}")
        return status
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Contract verification failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
