#!/usr/bin/env python3.13
"""Run the registered collection preparation workload in both dynamic Gateways."""

import argparse
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_receipt import input_paths, source_identity, workspace_inputs
from check import ROOT, digest, require
from system.baseline import read_json
from execution import execute, save
from performance.collection_prepare import SCOPE, verify_preparation_pairs
from performance.stage_observer import stage_baseline
from performance.observe_zero_rules import (
    BENCHMARK_INPUTS,
    BENCHMARK, REGISTRY, artifact, baseline_build_environment, build, installed_role, release_profile, selection_contract, workbook,
)

ROUND_TIMEOUT_SECONDS = 220
ROUND_FILES = {
    "events": "preparation.tsv",
    "peer": "channel-1-peer.jsonl",
    "process_resources": "process-resources.json",
    "phase_readback": "preparation-phases.json",
    "throughput": "preparation-throughput.json",
    "steady_start": "steady-start.prom",
    "steady_end": "steady-end.prom",
    "resident": "resident-owners.json",
    "retirement": "process-retirement.json",
    "gateway_report": "report.json",
    "sqlite": "sqlite-readback.json",
}


def build_role(directory, checkout, environment, role, original, prepared, before, after, extra):
    """Bind both hard-linked workload inputs to Cargo's actual Release outputs."""
    products, configuration = build(directory, checkout, environment, features=())
    events = directory / "cargo.jsonl"
    original_path, prepared_path = directory / "authored.json", directory / "instrumented.json"
    origin = source_identity(original)
    save(original_path, {"inputs_sha256": original})
    save(prepared_path, {"inputs_sha256": prepared, "origin_source_sha256": origin,
                         "before_sha256": before, "after_sha256": after})
    return products, configuration, {
        "checkout": str(checkout), "origin_source_sha256": origin,
        "instrumented_source_sha256": source_identity(prepared),
        "interface": "native_c_v3" if role == "candidate" else "rust_dynamic",
        **installed_role(role),
        "build_terminal": artifact(directory / "terminal.json"),
        "cargo_events": artifact(events),
        "host": products["host"], "driver": products["image"],
        "authored_source_inputs": artifact(original_path),
        "overlay_source_inputs": artifact(prepared_path),
        **extra,
    }


def measure_round(folder, role, topology, observation, metadata, products, inputs):
    """Run the actual independent peer and keep the parent and child terminals."""
    folder.mkdir()
    contract = selection_contract(metadata)
    image_allocations = bool(contract) or role == "candidate"
    plan = {
        "role": role, "source_sha256": metadata["origin_source_sha256"],
        **contract,
        "points": topology["points"], "period_ms": topology["period_ms"],
        "align_peer_start": True, "runtime_storage_bytes": 512 * 1024 * 1024,
        "preparation": {**observation, **({"image_allocations": True} if image_allocations else {}),
                        **({"persistent_plan": True} if metadata["interface"] == "native_c_v3" else {})},
        **products, **inputs,
    }
    schedule = folder / "schedule.json"
    save(schedule, plan)
    output = folder / "output"
    terminal = execute(["node", str(BENCHMARK), str(schedule), str(output)], folder, ROOT / "target",
                       ROUND_TIMEOUT_SECONDS, separate_stderr=True,
                       environment={**os.environ, "TMPDIR": str(folder)})
    terminal_path = folder / "terminal.json"
    save(terminal_path, terminal)
    if terminal["state"] != "PASSED":
        detail = Path(terminal["stderr"]["path"]).read_text(errors="replace").splitlines()[-9:]
        print("\n".join(detail), file=sys.stderr)
    require(terminal["state"] == "PASSED", f"The {role} preparation workload ended {terminal['state']}")
    references = {key: artifact(output / filename) for key, filename in ROUND_FILES.items()}
    if image_allocations:
        references["image_events"] = artifact(output / "preparation-image.tsv")
    return {**references, "terminal": artifact(terminal_path), "schedule": artifact(schedule)}


def paired_preparation(work, registry, modbus_peer, validator):
    """Interleave the approved roles and independently replay the complete raw measurements."""
    work.mkdir()
    require(all(path.is_file() and os.access(path, os.X_OK) for path in (modbus_peer, validator)),
            "Collection preparation needs the independent Modbus and XML validator executables")
    required = input_paths() | {
        Path(__file__).resolve(), REGISTRY, *BENCHMARK_INPUTS,
        Path(__file__).with_name("collection_prepare.py"),
        Path(__file__).with_name("observe_zero_rules.py"),
        Path(__file__).with_name("stage_observer.py"),
        ROOT / registry["baseline_reference"]["observer_sources"][SCOPE],
    }
    sources = workspace_inputs(work / "source-before", required)
    checkout = work / "baseline"
    base, frozen, staged, before, after = stage_baseline(checkout, registry, SCOPE)
    profile = release_profile(ROOT)
    configured = registry["host_profile"]
    require(configured["cargo_profile"] == "release" and release_profile(checkout) == profile
            and all(profile.get(key.replace("_", "-")) == value for key, value in configured.items()
                    if key != "cargo_profile")
            and digest(checkout / "rust-toolchain.toml") == sources["rust-toolchain.toml"],
            "Preparation builds must share the configured Release and compiler")
    compiler = subprocess.check_output(
        ["rustup", "show", "active-toolchain"], cwd=ROOT, text=True, timeout=15,
    ).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    baseline_environment = baseline_build_environment(work, environment)
    roles = {
        "baseline": build_role(work / "baseline-build", checkout, baseline_environment, "baseline",
                               frozen, staged, before, after, base),
        "candidate": build_role(work / "candidate-build", ROOT, environment, "candidate",
                                sources, sources, {}, {}, {}),
    }
    require(all(roles["baseline"][1][part]["profile"] == roles["candidate"][1][part]["profile"]
                for part in ("host", "image")), "Preparation builds used different actual Cargo profiles")
    require(all(not unit["features"] for _, profile, _ in roles.values() for unit in profile.values()),
            "Preparation must use ordinary Release host and driver artifacts")

    topology = registry["workloads"]["zero_rules"]["baseline_topology"]
    observation = {key: registry["observation"][key] for key in ("warmup_seconds", "measurement_seconds")}
    table = work / "channel-1.xlsx"
    workbook(table, 1, topology["points"])
    inputs = {
        "peer": artifact(modbus_peer), "validator": artifact(validator),
        "channels": [{"channel": 1, "point_rows": topology["points"], **artifact(table)}],
    }
    toolchain = subprocess.check_output(["rustc", "-vV"], cwd=ROOT, env=environment, text=True, timeout=15)
    machine = {"architecture": platform.machine(), "system": platform.system(), "release": platform.release()}
    target = next(line.removeprefix("host: ") for line in toolchain.splitlines() if line.startswith("host: "))
    build_context = {
        "profile": registry["host_profile"], "machine": machine, "toolchain": toolchain, "target": target,
        "feature_selection": {role: data[1] for role, data in roles.items()},
        "observer": {name: digest(ROOT / name) for name in (
            registry["baseline_reference"]["observer_sources"][SCOPE],
            "ng-gateway-core/src/collector/preparation_observer.rs",
            "ng-gateway-sdk/src/ffi/preparation_observer.rs",
        )},
    }
    recipe = work / "recipe.json"
    save(recipe, {
        **build_context, "topology": topology, "observation": observation,
        "harness": artifact(BENCHMARK),
        "harness_modules": {path.name: artifact(path) for path in sorted(BENCHMARK_INPUTS - {BENCHMARK})},
        "peer": inputs["peer"], "validator": inputs["validator"],
        "workbook": artifact(table),
    })
    manifests = {}
    for role, (_, _, metadata) in roles.items():
        path = work / f"{role}-manifest.json"
        save(path, {**metadata, **build_context})
        manifests[role] = artifact(path)
    count = registry["comparison"]["minimum_pairs"]
    pairs = []
    for number in range(1, count + 1):
        order = list(roles) if number % 2 else list(reversed(roles))
        folder = work / f"pair-{number}"
        folder.mkdir()
        runs = {}
        for role in order:
            product, _, manifest = roles[role]
            runs[role] = measure_round(folder / role, role, topology, observation, manifest, product, inputs)
        pairs.append({"pair": number, "order": order, "runs": runs})
    index = work / "preparation-receipt.json"
    save(index, {"schema_version": 4, "scope": SCOPE, "profile": "release",
                 "roles": manifests, "recipe": artifact(recipe), "pairs": pairs})
    require(sources == workspace_inputs(work / "source-after", required),
            "The primary workspace changed during collection preparation")
    return verify_preparation_pairs(index, registry, sources=sources, full=True), index


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--modbus-peer", required=True, type=Path)
    parser.add_argument("--validator", required=True, type=Path)
    args = parser.parse_args()
    try:
        registry = read_json(REGISTRY)
        with TemporaryDirectory(prefix="p01-preparation-", dir=ROOT / "target") as directory:
            report, _ = paired_preparation(Path(directory) / "workload", registry,
                                           args.modbus_peer.resolve(strict=True), args.validator.resolve(strict=True))
            print(json.dumps(report, sort_keys=True))
            return 0 if report["complete"] else 1
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as failure:
        parser.exit(1, f"Collection preparation failed: {failure}\n")


if __name__ == "__main__":
    sys.exit(main())
