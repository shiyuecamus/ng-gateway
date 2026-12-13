#!/usr/bin/env python3.13
"""Check actual existing wire behavior while the explicit foundation contracts are being built."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import build_events
from check import ROOT, digest, require, unique_object
from catalogue import REGISTRY, catalogue, read_json
from execution import run_recorded, run_verifier, save
from contracts.page_contract_codegen import qualification_inputs, qualify
from rust_cases import WORKER_TIMEOUT, run_cases, write_report
from contracts.sort_ownership import FIXTURE as SORT_INPUTS, qualify as qualify_sort_ownership

OPCUA_COMPILE = "opcua-macro-compile"
OPCUA_SOURCES = ROOT / "ng-gateway-southward/opcua/tests/macro_contract_compile"
OPCUA_CASES = {
    OPCUA_SOURCES / "ignored_metadata_and_thirty_two.rs": 0,
    OPCUA_SOURCES / "thirty_three_optional.rs": 1,
}
OPCUA_OPTIONAL_LIMIT = "OPC UA Binary structures support at most 32 optional fields"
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


def contract_obligations(rows):
    """Project the compiled registry onto the rules consumed by the semantic verifier."""
    assignments = {}
    for row in rows:
        for rule in row.get("groups", ()):
            assignments.setdefault(rule, []).append(row["id"])
    return assignments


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
    cases = catalogue("contracts")
    required_inputs = {REGISTRY, Path(__file__).resolve(), SORT_INPUTS / "expected.json",
                       *(SORT_INPUTS / name for name in ("pure.rs", "legacy.rs", "orphan.rs")),
                       *OPCUA_CASES}
    required_inputs.update(qualification_inputs())
    report = run_cases(directory, "contracts", cases, required_inputs,
                       all_features=False)
    report.update(
        scope="current_wire_contracts", coverage="incomplete",
        case_obligations=contract_obligations(cases),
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
