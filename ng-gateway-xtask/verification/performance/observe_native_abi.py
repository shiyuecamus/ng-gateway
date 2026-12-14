"""Measure the same Modbus collection through the approved dynamic interfaces."""

import os
from pathlib import Path
import platform
import subprocess
import sys

from performance.reference_history import reference_feature
from build_receipt import PROTOCOL_TESTS, input_paths, source_identity, toolchain, workspace_inputs
from evidence import ROOT, evaluate, digest, require
from execution import save
from performance.observe_mapped_json import execution_order, physical_coverage, recipe_for
from performance.observe_monitor import check_build_profiles
from performance.observe_zero_rules import (
    BENCHMARK_INPUTS,
    BENCHMARK, MODBUS_IMAGE, REGISTRY, artifact, baseline_build_environment, build, collect, installed_role, read_run, release_profile,
    selection_contract, verify_build, workbook,
)
from performance.paired_receipt import inside, read_receipt, verified_executable, verified_reference
from performance.stage_observer import baseline_sources, stage_baseline

SCOPE = "native_abi"
DIRECTORY = "native-abi"
RECEIPT = "native-abi-receipt.json"
ORIGINAL_OBSERVER = "ng-gateway-core/src/collection_observation.rs"
CURRENT_OBSERVER = "ng-gateway-native/src/collection_observation.rs"


def observer_inputs(registry):
    """Bind each executable input and both original observer placements."""
    return input_paths() | {
        Path(__file__).resolve(), REGISTRY, *BENCHMARK_INPUTS,
        *(BENCHMARK.with_name(name) for name in ("observe_zero_rules.py",
                                                "observe_mapped_json.py", "observe_monitor.py", "stage_observer.py")),
        PROTOCOL_TESTS / "fixtures/peers/modbus_tcp.c",
        Path(__file__).with_name("stage_observer.py"),
    }


def coordinates(index, role, recipe):
    """Recreate the exact one-channel workload using Cargo's pinned outputs."""
    inputs = index["inputs"]
    return {
        "source_sha256": index["source_sha256"][role], **index["products"][role],
        **(selection_contract(index) or installed_role(role)),
        "points": index["points"], **recipe, "native_abi": True,
        "align_peer_start": True, "runtime_storage_bytes": 512 * 1024 * 1024,
        "peer": inputs["peer"], "validator": inputs["validator"],
        "channels": [{"channel": 1, "point_rows": index["points"], **inputs["workbook"]}],
    }


def observed_round(work, role, plan, observation, collect_run):
    measured = collect_run(work, role, plan, observation)
    output = work / role
    report = read_receipt(output / "report.json")
    trace = output / "native-abi.tsv"
    total = plan["points"]
    require(report["native_abi_sha256"] == digest(trace) and len(report["channels"]) == 1,
            "The original dynamic collection report names a different trace or roster")
    channel, = report["channels"]
    require(read_receipt(output / "sqlite-readback.json") == [
        {"channel_id": channel["id"], "points": total, "devices": 1}],
        "The durable topology differs from the batch passed to the dynamic image")
    frame = measured["ingress"]
    bounds = evaluate("gateway", kind="native", path=str(trace), role=role, points=total,
                      window=observation, ingress=frame, installed=bool(selection_contract(plan)))
    peer = physical_coverage(output / "channel-1-peer.jsonl", total, len(bounds["batch_and_lease_ids"]))
    return {
        "state": "PASSED", "exit_code": 0, "resources": measured["process"], "ingress": frame,
        "collectors": measured["collectors"], "resident_owners": measured["resident_owners"],
        "native_abi_sha256": report["native_abi_sha256"], "ingress_sha256": measured["ingress_sha256"],
        "physical_coverage": peer, **bounds,
    }


def measured_pairs(work, index, registry, *, replay):
    """Run or replay every original interleaved comparison."""
    recipe = recipe_for(registry)
    rows, traces = [], set()
    for number in range(1, index["pairs"] + 1):
        folder = work / f"pair-{number}"
        if not replay:
            folder.mkdir()
        order, results = execution_order(number), {}
        for role in order:
            plan = coordinates(index, role, recipe)
            try:
                actual = observed_round(folder, role, plan, recipe["observation"], read_run if replay else collect)
                for key in ("ingress_sha256", "native_abi_sha256"):
                    require(actual[key] not in traces, f"Reused original dynamic observation: {key}")
                    traces.add(actual[key])
            except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                if replay:
                    raise
                actual = {"state": "FAILED", "detail": str(error).replace(str(folder) + "/", "")}
            results[role] = actual
            if not replay:
                print(f"native_abi pair {number} {role} {actual['state']} {actual.get('detail', '')}",
                      file=sys.stderr, flush=True)
        rows.append({"pair": number, "order": order, "results": results})
        if any(result["state"] != "PASSED" for result in results.values()):
            break
    return rows


def summarize(index, pairs, registry):
    return {
        "suite": "foundation", "scope": SCOPE, "points": index["points"], "profile": registry["host_profile"],
        "source_sha256": index["source_sha256"]["candidate"], "baseline_commit": index["baseline_commit"],
        "baseline_source_sha256": index["source_sha256"]["baseline"],
        "baseline_overlay_sha256": index["baseline_overlay_sha256"], "compiler": index["compiler"],
        "machine": index["machine"], "cargo_events_sha256": index["cargo_events_sha256"],
        "products": {role: {name: value["sha256"] for name, value in members.items()}
                     for role, members in index["products"].items()},
        **evaluate("comparison", metric="accepted", pairs=pairs, policy=registry["comparison"]),
    }


def verify_native_abi(receipt, registry, sources):
    """Verify the frozen sources and calculate the comparison from original boundaries."""
    work = inside(receipt.parent / DIRECTORY)
    index = read_receipt(receipt)
    require(index["schema_version"] == 2 and index["machine"] == platform.machine()
            and index["compiler"] == toolchain() and type(index["pairs"]) is int
            and index["pairs"] >= registry["comparison"]["minimum_pairs"]
            and index["points"] == registry["workloads"]["zero_rules"]["baseline_topology"]["points"],
            "Dynamic collection lacks the approved complete pair set, machine or toolchain")
    snapshot = index["inputs_sha256"]
    require({path.relative_to(ROOT).as_posix() for path in observer_inputs(registry)} <= snapshot.keys()
            and set(snapshot) <= sources.keys() and all(sources[name] == value for name, value in snapshot.items())
            and source_identity(snapshot) == index["source_sha256"]["candidate"],
            "The measured current dynamic collection source changed")
    commit, frozen, _, overlay = baseline_sources(registry, SCOPE)
    staged = {**frozen, **overlay}
    require(commit == index["baseline_commit"] and source_identity(frozen) == index["source_sha256"]["baseline"]
            and source_identity(staged) == index["baseline_overlay_sha256"]
            and all(digest(work / "baseline" / name) == value for name, value in staged.items()),
            "The dynamic collection used a different Git baseline or observer")
    inputs, products = index["inputs"], index["products"]
    require(inputs.keys() == {"peer", "validator", "workbook"} and products.keys() == {"baseline", "candidate"},
            "Missing actual dynamic collection inputs or build roles")
    for name in ("peer", "validator"):
        verified_executable(inputs[name])
    require(verified_reference(inputs["workbook"]) == work / "channel-1.xlsx", "Unexpected Modbus workbook")
    builds = {}
    for role, refs in products.items():
        checkout, target = (work / "baseline", work / "baseline-target") if role == "baseline" else (ROOT, ROOT / "target")
        features = () if role == "candidate" else (reference_feature(),)
        builds[role] = verify_build(work / f"{role}-build", checkout, target, features,
                                    {"image": MODBUS_IMAGE}, refs)
    check_build_profiles(builds["baseline"], builds["candidate"], registry)
    require(index["cargo_events_sha256"] == {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
            "The actual Cargo dynamic-image build events changed")
    return summarize(index, measured_pairs(work, index, registry, replay=True), registry)


def paired_native_abi(work, registry, peer, validator):
    """Build both source roles and observe the actual independently loaded Modbus libraries."""
    require(all(path.is_file() and os.access(path, os.X_OK) for path in (peer, validator)),
            "Native collection requires the independent Modbus peer and XML validator")
    work.mkdir(exist_ok=True)
    required = observer_inputs(registry)
    sources = workspace_inputs(work / "source-before", required)
    original = work / "baseline"
    reference, frozen, staged, _, _ = stage_baseline(original, registry, SCOPE)
    profile = release_profile(ROOT)
    require(registry["host_profile"]["cargo_profile"] == "release" and release_profile(original) == profile
            and all(profile.get(key.replace("_", "-")) == value for key, value in registry["host_profile"].items()
                    if key != "cargo_profile")
            and frozen["rust-toolchain.toml"] == sources["rust-toolchain.toml"],
            "The two original dynamic interfaces must share the compiler, profile and observer")
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True, timeout=15).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    old, old_profile = build(work / "baseline-build", original, baseline_build_environment(work, environment),
                             features=(reference_feature(),))
    current, current_profile = build(work / "candidate-build", ROOT, environment, features=())
    check_build_profiles(old_profile, current_profile, registry)
    points = registry["workloads"]["zero_rules"]["baseline_topology"]["points"]
    table = work / "channel-1.xlsx"
    workbook(table, 1, points)
    products = {"baseline": old, "candidate": current}
    index = {
        "schema_version": 2, "pairs": registry["comparison"]["minimum_pairs"], "points": points, **reference,
        "source_sha256": {"baseline": source_identity(frozen), "candidate": source_identity(sources)},
        "inputs_sha256": sources, "baseline_overlay_sha256": source_identity(staged),
        "machine": platform.machine(), "compiler": toolchain(), "products": products,
        "inputs": {"peer": artifact(peer), "validator": artifact(validator), "workbook": artifact(table)},
        "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
    }
    pairs = measured_pairs(work, index, registry, replay=False)
    require(workspace_inputs(work / "source-after", required) == sources,
            "The main workspace changed during original dynamic collection measurements")
    save(work.parent / RECEIPT, index)
    return summarize(index, pairs, registry)
