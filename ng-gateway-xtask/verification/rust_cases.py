#!/usr/bin/env python3.13
"""Execute and verify exact Release libtest cases from the current Cargo artifacts."""
from collections import defaultdict
import json
import os
from pathlib import Path
import re
import subprocess

from build_receipt import (BuildReceipt, build_events, external_inputs, input_paths,
                           source_identity, toolchain, workspace_inputs)
from check import ROOT, digest, gate_source_items, require, source_bindings_identity
from system.baseline import cargo_targets, read_json
from execution import run_recorded

WORKER_TIMEOUT = 2400
CASE_TIMEOUT = 120
LIBTEST_CASE = re.compile(r"(?P<name>\S+): test")
LIBTEST_RESULT = re.compile(r"test result: ok\. 1 passed; 0 failed; 0 ignored; .*")

def current_packages(directory, cases):
    """Bind the registered target coordinates to the current locked Cargo workspace."""
    status, output = run_recorded(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        directory / "cargo-metadata",
    )
    require(status == 0, "Could not read current Cargo workspace metadata")
    return select_packages(read_json(output), cases)


def select_packages(metadata, cases):
    """Resolve the workspace package and target for each required case."""
    require(metadata["version"] == 1 and Path(metadata["workspace_root"]).resolve() == ROOT,
            "System metadata names a different workspace or schema")
    membership = set(metadata["workspace_members"])
    packages = {row["name"]: row for row in metadata["packages"] if row["id"] in membership}
    targets = cargo_targets(metadata)
    selected = {}
    for case in cases:
        key = case["package"], case["target"]
        require(key in targets, f"Required system case lacks its declared target: {case['id']}")
        selected[key] = (packages[case["package"]], targets[key])
    return selected


def cargo_binary_bindings(events, artifacts):
    """Resolve each package's normal binaries for a direct Cargo libtest invocation."""
    packages = defaultdict(dict)
    for row in events:
        if (row.get("reason") != "compiler-artifact" or not row.get("executable")
                or row["profile"]["test"] or row["target"]["kind"] != ["bin"]):
            continue
        path = Path(row["executable"])
        require(path.parent == artifacts / "release" and path.resolve(strict=True) == path and path.is_file(),
                f"The selected package binary escaped its build: {path}")
        programs = packages[row["manifest_path"]]
        require(programs.setdefault(row["target"]["name"], path) == path, "Ambiguous Cargo package binary")
    return packages


def cargo_test_environment(programs):
    """Recreate Cargo's runtime selection when replaying one exact test binary."""
    return {**{key: value for key, value in os.environ.items() if not key.startswith("CARGO_BIN_EXE_")},
            **{f"CARGO_BIN_EXE_{name}": str(path) for name, path in programs.items()}}


def artifact_paths(output, selected, target_directory):
    """Require one actual libtest executable in the expected Cargo profile and directory."""
    entries = defaultdict(set)
    for item in build_events(output):
        if item.get("reason") == "compiler-artifact" and item.get("executable") and item["profile"]["test"]:
            target = item["target"]
            source = Path(target["src_path"]).resolve()
            entries[(item["package_id"], source)].add(Path(item["executable"]))
    paths = {}
    for key, (package, target) in selected.items():
        matches = entries[(package["id"], target.source)]
        require(len(matches) == 1, f"Cargo omitted or repeated the libtest artifact for {key}")
        artifact, = matches
        artifact = artifact.resolve(strict=True)
        require(target_directory in artifact.parents and artifact.is_file()
                and artifact.parent.name == "deps" and artifact.parent.parent.name == "release",
                f"System test artifact escaped the Cargo target: {key}")
        paths[key] = artifact
    return paths


def listed_cases(output):
    """Collect the exact case identifiers reported by libtest for this artifact."""
    names = []
    for line in output.read_text().splitlines():
        if match := LIBTEST_CASE.fullmatch(line):
            names.append(match["name"])
    require(names and len(set(names)) == len(names), "Libtest listed zero or duplicate test names")
    return set(names)


def verify_case(output, name):
    """Accept only one actual successful execution of this exact required test."""
    lines = output.read_text().splitlines()
    starts = [index for index, line in enumerate(lines) if line == "running 1 test"]
    completed = [index for index, line in enumerate(lines) if LIBTEST_RESULT.fullmatch(line)]
    labels = (f"test {name} ... ", f"test {name} - should panic ... ")
    named = [(index, line.removeprefix(label)) for index, line in enumerate(lines)
             for label in labels if line.startswith(label)]
    if len(starts) != 1 or len(named) != 1 or len(completed) != 1:
        return False
    (index, status), = named
    if not starts[0] < index < completed[0]:
        return False
    # Native logging can write directly to stdout between libtest's case label
    # and its result. The standalone result must still follow this exact case.
    if status == "ok":
        return True
    intervening = lines[index + 1:completed[0]]
    return (not status.startswith(("FAILED", "ignored"))
            and not any(line == "FAILED" or line.startswith("ignored") for line in intervening)
            and intervening.count("ok") == 1)


def run_cases(directory, gate, cases, required_inputs, *, all_features=True, phase="P01"):
    """Build the actual Cargo packages, enumerate cases, and retain every outcome."""
    bindings = current_packages(directory, cases)
    roots = {key: Path(package["manifest_path"]).parent for key, (package, _) in bindings.items()}
    paths = input_paths() | required_inputs
    paths.update(ROOT / case["source"] for case in cases)
    paths.update(target.source for _, target in bindings.values())
    paths.update(Path(package["manifest_path"]) for package, _ in bindings.values())

    sources = workspace_inputs(directory / "source-tree-before", paths)
    def binding_identity():
        if phase == "P01":
            return source_bindings_identity()
        phase_registries = {
            "P03": "ng-gateway-xtask/verification/system/lifecycle-cases.json",
            "P05": "ng-gateway-xtask/verification/system/phase-five-cases.json",
            "P06": "ng-gateway-xtask/verification/system/phase-six-cases.json",
        }
        require(phase in phase_registries, f"Unknown system case phase: {phase}")
        return digest(ROOT / phase_registries[phase])

    source_bindings = binding_identity()
    selectors = [part for package in sorted({key[0] for key in bindings}) for part in ("-p", package)]
    targets = {key[1] for key in bindings}
    target_selectors = ["--lib"] if "lib" in targets else []
    binary_names = {
        target["name"] for package, _ in bindings.values() for target in package["targets"]
        if target["kind"] == ["bin"] and (package["name"], target["name"]) in bindings
    }
    for name in sorted(targets - {"lib"}):
        target_selectors.extend(("--bin" if name in binary_names else "--test", name))
    features = ["--all-features"] if all_features else []
    build = ["cargo", "test", "--locked", "--release", *features, "--no-run",
             "--message-format=json-render-diagnostics", "-j", "2", *selectors, *target_selectors]
    receipt = BuildReceipt.load(directory) if phase == "P01" else None
    if receipt is None:
        status, events = run_recorded(build, directory / "cargo-artifacts", timeout=WORKER_TIMEOUT - 600)
        require(status == 0, "The current test build failed")
        identity = {
            "scope": "gate_release_build", "source_sha256": source_identity(sources),
            "cargo_lock_sha256": sources["Cargo.lock"], "toolchain": toolchain(),
            "profile": "release", "feature_selection": "all-features" if all_features else "default",
            "cargo_events_sha256": digest(events), "external_inputs": external_inputs(),
            "source_bindings_sha256": source_bindings,
        }
    else:
        identity, events = receipt.identity, directory / "cargo-artifacts.stdout"
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
    artifacts = artifact_paths(events, bindings, target)
    product_root = Path(receipt.manifest["artifact_target"]) if receipt else target
    programs = cargo_binary_bindings(build_events(events), product_root)
    by_case = {key: programs.get(package["manifest_path"], {}) for key, (package, _) in bindings.items()}
    case_files = set(artifacts.values()) | {path for group in by_case.values() for path in group.values()}

    def artifact_inputs():
        return {path: digest(path) for path in case_files}

    binaries = artifact_inputs()
    if receipt is not None:
        receipt.verify_executables(binaries)
    inventory = {}
    for key, path in artifacts.items():
        status, output = run_recorded([str(path), "--list", "--format", "terse"],
                                      directory / f"list-{key[0]}-{key[1]}", cwd=roots[key])
        require(status == 0, f"Could not enumerate system tests for {key}")
        inventory[key] = listed_cases(output)
    rows = []
    for case in cases:
        key = case["package"], case["target"]
        path = artifacts[key]
        outcome = "MISSING"
        if case["name"] in inventory[key]:
            try:
                status, output = run_recorded(
                    [str(path), case["name"], "--exact", "--test-threads=1"],
                    directory / f"case-{case['id']}", cwd=roots[key], environment=cargo_test_environment(by_case[key]),
                )
            except subprocess.TimeoutExpired:
                outcome = "TIMEOUT"
            else:
                outcome = "FAILED" if status else ("PASSED" if verify_case(output, case["name"]) else "NO_PASS")
        rows.append({**case, "state": outcome, "artifact": str(path), "artifact_sha256": binaries[path]})
    require(sources == workspace_inputs(directory / "source-tree-after", paths)
            and binaries == artifact_inputs() and source_bindings == binding_identity(),
            "System verification inputs changed during execution")
    if receipt is not None:
        receipt.verify_executables(binaries)
    else:
        require(identity["external_inputs"] == external_inputs(), "Test build external inputs changed")
    passed = [row for row in rows if row["state"] == "PASSED"]
    items, missing = {}, []
    if phase == "P01":
        items, missing = gate_source_items(gate, {
            row["id"]: {key: row[key] for key in ("state", "package", "target", "name",
                                                 "artifact", "artifact_sha256")}
            for row in rows
        })
    return {
        "phase": phase, "selected_profile": "release",
        "feature_selection": identity["feature_selection"], "build": identity,
        "cargo_target_selectors": target_selectors, "source_scope": "workspace_rust_and_cargo",
        "inputs_sha256": sources,
        "cargo_events_sha256": digest(events), "cases": rows, "passed": len(passed),
        "source_items": items, "missing_source_scenarios": missing,
    }


def write_report(directory, report):
    """Publish the case report after its inputs and the terminal results have been verified."""
    with (directory / "report.json").open("x") as stream:
        json.dump(report, stream, indent=2)
        stream.write("\n")
