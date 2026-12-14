#!/usr/bin/env python3.13
"""Execute and verify exact Release libtest cases from the current Cargo artifacts."""
import json
import os
from pathlib import Path

from build_receipt import (BuildReceipt, external_inputs, input_paths,
                           source_identity, toolchain, workspace_inputs)
from evidence import ROOT, digest, require, evaluate
from catalogue import REGISTRY, catalogue
from execution import run_recorded

WORKER_TIMEOUT = 2400


def select_units(directory, cases, events=None, *, target=None, outputs=None, all_features=True):
    """Exchange locked metadata and build products with the Rust selector."""
    metadata = directory / "cargo-metadata.stdout"
    if events is None:
        status, metadata = run_recorded(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
            directory / "cargo-metadata",
        )
        require(status == 0, "Could not read current Cargo workspace metadata")
    selected = evaluate("cargo_targets", metadata=str(metadata),
                        keys=sorted({(row["package"], row["target"]) for row in cases}),
                        events=str(events) if events else None, target=str(target), outputs=str(outputs),
                        all_features=all_features)
    if events is None:
        return {(row["package"], row["target"]): row for row in selected}
    return {(row["unit"]["package"], row["unit"]["target"]): row for row in selected}


def cargo_test_environment(programs):
    """Recreate Cargo's runtime selection when replaying one exact test binary."""
    return {**{key: value for key, value in os.environ.items() if not key.startswith("CARGO_BIN_EXE_")},
            **{f"CARGO_BIN_EXE_{name}": str(path) for name, path in programs.items()}}


def run_cases(directory, gate, cases, required_inputs, *, all_features=True, suite="foundation"):
    """Build the actual Cargo packages, enumerate cases, and retain every outcome."""
    bindings = select_units(directory, cases)
    paths = input_paths() | required_inputs
    paths.update(ROOT / case["source"] for case in cases)
    paths.update(Path(unit["source"]) for unit in bindings.values())
    paths.update(Path(unit["manifest"]) for unit in bindings.values())

    sources = workspace_inputs(directory / "source-tree-before", paths)
    def binding_identity():
        if suite == "foundation":
            return evaluate("bindings")["sha256"]
        return source_identity({path.name: digest(path) for path in REGISTRY.parent.glob("*.rs")})

    source_bindings = binding_identity()
    selectors = [part for package in sorted({key[0] for key in bindings}) for part in ("-p", package)]
    targets = {key[1] for key in bindings}
    target_selectors = ["--lib"] if "lib" in targets else []
    binary_names = {row["target"] for row in bindings.values() if row["declaration"]["kind"] == ["bin"]}
    for name in sorted(targets - {"lib"}):
        target_selectors.extend(("--bin" if name in binary_names else "--test", name))
    features = ["--all-features"] if all_features else []
    build = ["cargo", "test", "--locked", "--release", *features, "--no-run",
             "--message-format=json-render-diagnostics", "-j", "2", *selectors, *target_selectors]
    receipt = BuildReceipt.load(directory) if suite == "foundation" else None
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
    product_root = Path(receipt.manifest["artifact_target"]) if receipt else target
    emitted = select_units(directory, cases, events, target=target, outputs=product_root, all_features=all_features)
    artifacts = {key: Path(row["artifact"]) for key, row in emitted.items()}
    by_case = {key: {name: Path(path) for name, path in row["unit"]["programs"].items()}
               for key, row in emitted.items()}
    case_files = set(artifacts.values()) | {path for group in by_case.values() for path in group.values()}

    def artifact_inputs():
        return {path: digest(path) for path in case_files}

    binaries = artifact_inputs()
    if receipt is not None:
        receipt.verify_executables(binaries)
    with (directory / "product-root.json").open("x") as manifest:
        json.dump(str(product_root), manifest)
    rows = catalogue(suite if gate == "system" else gate, directory)
    require(len(rows) == len(cases), "Unexpected result count")
    for case, row in zip(cases, rows, strict=True):
        key = (case["package"], case["target"])
        require(all(row.get(name) == value for name, value in case.items())
                and row["artifact"] == str(artifacts[key]) and row["artifact_sha256"] == binaries[artifacts[key]],
                "Case runner disagrees with the original Cargo selection")
    require(sources == workspace_inputs(directory / "source-tree-after", paths)
            and binaries == artifact_inputs() and source_bindings == binding_identity(),
            "System verification inputs changed during execution")
    if receipt is not None:
        receipt.verify_executables(binaries)
    else:
        require(identity["external_inputs"] == external_inputs(), "Test build external inputs changed")
    passed = [row for row in rows if row["state"] == "PASSED"]
    items, missing = {}, []
    if suite == "foundation":
        items, missing = evaluate("source_observations", gate=gate, observed={
            row["id"]: {key: row[key] for key in ("state", "package", "target", "name",
                                                 "artifact", "artifact_sha256")}
            for row in rows
        })
    return {
        "suite": suite, "selected_profile": "release",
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
