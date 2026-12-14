#!/usr/bin/env python3.13
"""Identify reviewed non-module Rust inputs from their current source consumers."""

import hashlib
import json
import os
from pathlib import Path
import re
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from execution import CONTRACT_RULES_ENV, RECEIPT_ENV, WORKER_ROOT_ENV
from system.identity_template_proof import IDENTITY, TEMPLATE, verify_identity_template
from architecture.native_test_cases import CATALOGUE_ENV

CONTRACT_WORKER = "ng-gateway-xtask/verification/contracts/contracts_check.py"
CONTRACT_REPLAY = "ng-gateway-xtask/verification/command_receipt.py"
GENERATED_SDK = "sdk_build_identity.rs"


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def source(root, name):
    path = root / name
    require(path.resolve(strict=True) == path and path.is_file(), f"Unbound source {name}")
    return path.read_bytes()


def sdk_generated_outputs(root):
    """Observe the exact include file named by rustc's Release dep-info."""
    from build_receipt import BuildReceipt, build_events
    from evidence import digest
    from execution import MAXIMUM_LOG_BYTES

    if not os.environ.get(RECEIPT_ENV):
        return []
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
    with TemporaryDirectory(prefix="sdk-layout-", dir=target) as temporary:
        build = BuildReceipt.load(Path(temporary), copy_events=False)
    require(build is not None, "No current Release build for the generated SDK layout")
    events = build_events(build.events)
    manifest = root / "ng-gateway-sdk/Cargo.toml"
    roles = [row for row in events if row["reason"] == "compiler-artifact"
             and row["manifest_path"] == str(manifest) and not row["profile"]["test"]
             and row["target"]["kind"] == ["lib"] and row["target"]["name"] == "ng_gateway_sdk"]
    require(roles, "The current Release contains no SDK library roles")
    result = {}
    for row in roles:
        generated = {Path(message["out_dir"]) / GENERATED_SDK for message in events
                     if message["reason"] == "build-script-executed" and message["package_id"] == row["package_id"]}
        libraries = [Path(name) for name in row["filenames"] if name.endswith(".rlib")]
        require(libraries, "The SDK Cargo unit contains no Release Rust library")
        for library in libraries:
            require(library.resolve(strict=True) == library and library.parent == target / "release/deps",
                    "SDK library escaped the shared Release target")
            dependencies = library.with_name(library.stem.removeprefix("lib") + ".d")
            require(dependencies.resolve(strict=True) == dependencies and dependencies.stat().st_size <= MAXIMUM_LOG_BYTES,
                    "SDK compiler dependency information escaped its expected role")
            raw = dependencies.read_text()
            named = [output for output in generated
                     if re.search(r"(?:^|\s)" + re.escape(str(output).replace(" ", "\\ ")) + r"(?:[:\s]|$)", raw)]
            require(len(named) == 1, "SDK compiler dep-info must identify one generated source")
            output, = named
            require(output.resolve(strict=True) == output and output.is_relative_to(target / "release/build")
                    and output.is_file() and output.stat().st_size <= MAXIMUM_LOG_BYTES,
                    "Generated SDK source escaped its Cargo OUT_DIR")
            facts = {"output": str(output), "sha256": digest(output), "dep_info_sha256": digest(dependencies)}
            require(result.setdefault(str(library), facts) == facts, "Conflicting SDK compiler dependency evidence")
    build.verify_executables({})
    return [{"library": library, **facts} for library, facts in sorted(result.items())]


def identity(root, proof=None):
    evidence = {}

    def verify(_inputs):
        require(proof, "Awaiting the current Native identity test")
        try:
            evidence.update(verify_identity_template(root, Path(proof)))
        except (KeyError, TypeError, IndexError) as error:
            raise ValueError(f"Invalid identity template proof: {error}") from error

    result = classify(root, TEMPLATE, "runtime_rustc_template", "ng-gateway-test-support", (IDENTITY,), verify)
    if result["state"] == "authored_wiring_confirmed":
        result["state"] = "compiler_evidence_confirmed"
        result["detail"] = "The current Native test compiled and loaded both roles and retired their fixture owners."
        result["inputs_sha256"].update(evidence)
    return result


def contracted_rules(root):
    """Reuse the current normal Contracts output and its replayed rule obligations."""
    from build_receipt import BuildReceipt
    from evidence import digest
    from command_receipt import read_json, verify_command, worker_outcome

    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
    directory = Path(os.environ[CONTRACT_RULES_ENV])
    require(directory.resolve(strict=True) == directory and directory.is_relative_to(target),
            "Contract rule evidence escaped the active command run")
    with TemporaryDirectory(prefix="contract-rules-", dir=target) as temporary:
        build = BuildReceipt.load(Path(temporary), copy_events=False)
    require(build is not None and build.manifest["root"] == str(root),
            "Contract rules require this run's workspace Release")
    terminal, log, manifest = (directory / name for name in
                               ("terminal.json", "command.log", "workspace-inputs.json"))
    verify_command("cargo xtask verify contracts", read_json(terminal), log, manifest)
    command_inputs = read_json(manifest)["inputs_sha256"]
    require(all(command_inputs.get(path) == sha for path, sha in build.manifest["inputs_sha256"].items()),
            "Contract rule verification used a different workspace source")
    worker, _ = worker_outcome("contracts", log)
    report_path = worker / "report.json"
    verified = read_json(report_path)
    require(verified["build"]["receipt_sha256"] == build.identity["receipt_sha256"]
            and verified["build"]["cargo_events_sha256"] == build.identity["cargo_events_sha256"],
            "Contract rule cases used another Release")
    return {"rules": sorted(verified["case_obligations"]), "report_sha256": digest(report_path)}


def verify_opcua_outputs(root, worker, build_path):
    """Verify the existing Contracts compiler results against the shared Release."""
    from evidence import digest
    from contracts.contracts_check import OPCUA_COMPILE, opcua_compile_evidence, opcua_release_units
    from command_receipt import read_json

    build = read_json(build_path)
    target = Path(build["target"])
    require(build["root"] == str(root) and build["profile"] == "release"
            and worker.resolve(strict=True) == worker and worker.is_relative_to(target)
            and build_path.resolve(strict=True) == build_path,
            "OPC UA compiler output is outside the current Release run")
    terminal = read_json(worker / "terminal.json")
    require(terminal["cwd"] == str(root) and terminal["target"] == str(target)
            and terminal["state"] in {"PASSED", "FAILED"} and terminal["exit_code"] in {0, 1}
            and terminal["argv"][1:] == ["-B", str(root / CONTRACT_WORKER), "--worker", str(worker)]
            and terminal["log"] == {"path": str(worker / "command.log"), "sha256": digest(worker / "command.log")}
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit")),
            "OPC UA compiler output has no observed Contracts worker terminal")
    report = read_json(worker / "report.json")
    events = worker / "cargo-artifacts.stdout"
    require(report["build"]["source_sha256"] == build["source_sha256"]
            and report["build"]["receipt_sha256"] == digest(build_path)
            and digest(events) == report["build"]["cargo_events_sha256"] == build["cargo_events_sha256"],
            "OPC UA compiler output and the shared Release disagree")
    directory = worker / OPCUA_COMPILE
    observed = opcua_compile_evidence(directory, directory.joinpath, events,
                                      opcua_release_units(events, target), report["inputs_sha256"])
    require(report["opcua_macro_compile"] == read_json(directory / "report.json") == observed,
            "OPC UA compiler outputs differ from actual stage results")
    return {case["source"]: case for case in observed["cases"]}


def opcua_fixtures(root, worker_root=None, build_path=None):
    from contracts.contracts_check import OPCUA_CASES, ROOT as contracts_root

    evidence = None
    detail = "Awaiting the current Contracts rustc results"
    if worker_root and build_path:
        try:
            evidence = verify_opcua_outputs(root, Path(worker_root) / "contracts", Path(build_path))
        except (KeyError, OSError, TypeError, ValueError) as error:
            detail = str(error)
    results = []
    for fixture, expected in OPCUA_CASES.items():
        name = fixture.relative_to(contracts_root).as_posix()

        def verify(inputs):
            require(evidence is not None, detail)
            observation = evidence.get(name)
            require(observation and observation["exit_code"] == expected
                    and observation["source_sha256"] == hashlib.sha256(inputs[name]).hexdigest(),
                    f"Missing exact current OPC UA compiler outcome: {name}")

        row = classify(root, name, "contracts_rustc_fixture", "ng-driver-opcua",
                       (CONTRACT_WORKER, CONTRACT_REPLAY), verify)
        if row["state"] == "authored_wiring_confirmed":
            row["state"] = "compiler_evidence_confirmed"
            row["detail"] = f"The current Contracts worker observed this fixture exit {expected}."
        results.append(row)
    return results


def classify(root, name, kind, package, consumers, verify):
    inputs = {}
    try:
        for path in (name, *consumers):
            inputs[path] = source(root, path)
        verify(inputs)
        detail = "Current CI rustc and execution wiring, and observer staging source linkage, are verified."
        state = "authored_wiring_confirmed"
    except (OSError, ValueError) as error:
        state = "deferred"
        detail = str(error)
    return {"source": name, "kind": kind, "package": package, "state": state, "detail": detail,
            "inputs_sha256": {path: hashlib.sha256(data).hexdigest() for path, data in inputs.items()}}


if __name__ == "__main__":
    workspace = Path.cwd().resolve()
    if sys.argv[1:] == ["--sdk-generated"]:
        print(json.dumps(sdk_generated_outputs(workspace)))
    elif sys.argv[1:] == ["--contract-rules"]:
        print(json.dumps(contracted_rules(workspace)))
    else:
        print(json.dumps([identity(workspace, os.environ.get(CATALOGUE_ENV)),
                          *opcua_fixtures(workspace, os.environ.get(WORKER_ROOT_ENV), os.environ.get(RECEIPT_ENV))]))
