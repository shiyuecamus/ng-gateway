#!/usr/bin/env python3.13
"""Run the registered foundation performance observations."""
import argparse
from collections import defaultdict
import csv
import json
from itertools import product
from pathlib import Path
import os
from shutil import copyfile
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from build_receipt import source_identity, workspace_inputs
from performance.paired_receipt import REFERENCE
from evidence import ROOT, digest, require, evaluate
from catalogue import read_json
from checkout import checkout_identity
from command_receipt import command_inputs, compact_performance
from execution import MAXIMUM_LOG_BYTES, WORKER_ROOT_ENV, retain_summary, run_recorded, run_verifier, save
from performance import collection_prepare
from performance.observe_delivery import (
    RECEIPT as DELIVERY_RECEIPT, ROUND_TIMEOUT_SECONDS as DELIVERY_TIMEOUT_SECONDS, SCOPES as DELIVERY_SCOPES,
    WORK_DIRECTORY as DELIVERY_DIRECTORY, paired_delivery, shapes as delivery_shapes, verify_delivery,
)
from performance.observe_dirty import (
    DIRECTORY as DIRTY_DIRECTORY, RECEIPT as DIRTY_RECEIPT, SCOPES as DIRTY_SCOPES,
    FIXED_REUSE_ENV, complete_observation, paired_dirty, shapes as dirty_shapes, verify_dirty_pairs,
)
from performance.observe_mapped_json import (
    RECEIPT as MAPPING_RECEIPT, ROUND_TIMEOUT_SECONDS as MAPPING_TIMEOUT_SECONDS, SCOPE as MAPPING_SCOPE,
    WORK_DIRECTORY as MAPPING_DIRECTORY, paired_mapping, verify_mapping,
)
from performance.observe_monitor import (
    RECEIPT as MONITOR_RECEIPT, ROUND_TIMEOUT_SECONDS as MONITOR_TIMEOUT_SECONDS, SCOPE as MONITOR_SCOPE,
    WORK_DIRECTORY as MONITOR_DIRECTORY, paired_monitor, verify_monitor,
)
from performance.observe_native_abi import (
    DIRECTORY as NATIVE_ABI_DIRECTORY, RECEIPT as NATIVE_ABI_RECEIPT, SCOPE as NATIVE_ABI_SCOPE,
    paired_native_abi, verify_native_abi,
)
from performance.observe_preparation import ROUND_TIMEOUT_SECONDS as PREPARATION_TIMEOUT_SECONDS, paired_preparation
from performance.observe_snapshot import (
    RECEIPT as SNAPSHOT_RECEIPT, ROUND_TIMEOUT_SECONDS as SNAPSHOT_TIMEOUT_SECONDS, SCOPE as SNAPSHOT_SCOPE,
    WORK_DIRECTORY as SNAPSHOT_DIRECTORY, paired_snapshot, verify_snapshot,
)
from performance.observe_zero_rules import (
    BUILD_TIMEOUT_SECONDS, DIRECTORY as ZERO_DIRECTORY, PEER_ENV, RECEIPT as ZERO_RECEIPT,
    LIFECYCLE_CANCELLATION_POLICY, ROUND_TIMEOUT_SECONDS, SCALES, SCOPE as ZERO_SCOPE, VALIDATOR_ENV,
    paired_observations, verify_zero_rules,
    ZERO_REUSE_ENV,
)
from performance.paired_receipt import RECEIPT_ENV, inside, verify_pairs
from rust_cases import WORKER_TIMEOUT, write_report

PACKAGE = "ng-gateway-bench"
BINARY = "sdk_mapping_profile"
POINTS = (1, 100, 1000)
TRIALS = 5
ITERATIONS = 64
STAGES = ("compile_ns", "materialize_input_ns", "apply_ns")
REGISTRY = Path(__file__).resolve().with_name("workloads.json")
RESUME_ENV = "NG_GATEWAY_COMPARISON_RESUME_FROM"
RESUME_SCRIPT = ROOT / "ng-gateway-xtask/tests/resume_comparison.py"

def trials(records):
    """Reject missing, repeated, and unusable measurement coordinates."""
    measurements = defaultdict(list)
    expected = set(product(POINTS, range(1, TRIALS + 1), range(1, ITERATIONS + 1)))
    with records.open(newline="") as stream:
        reader = csv.DictReader(stream)
        require(reader.fieldnames == ["points", "trial", "iteration", *STAGES],
                "Unexpected SDK mapping measurement columns")
        for row in reader:
            require(None not in row, "Mapping measurement has undeclared fields")
            coordinate = tuple(int(row[column]) for column in ("points", "trial", "iteration"))
            require(coordinate in expected, f"Unregistered or repeated mapping sample {coordinate}")
            expected.remove(coordinate)
            for stage in STAGES:
                value = int(row[stage])
                require(value > 0, f"Mapping timer returned an unusable sample {coordinate}")
                measurements[(*coordinate[:2], stage)].append(value)
    require(not expected, f"Missing {len(expected)} required mapping samples")
    return [{"point_count": points, "trial": trial, "stage": stage,
             "observations": len(samples), **evaluate("gateway", kind="distribution", samples=samples)}
            for (points, trial, stage), samples in sorted(measurements.items())]


def binary_artifact(directory):
    """Resolve the Release benchmark executable from its Cargo compiler event."""
    status, meta_path = run_recorded(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        directory / "cargo-metadata",
    )
    require(status == 0, "Could not resolve the current benchmark package")
    metadata = read_json(meta_path)
    require(Path(metadata["workspace_root"]).resolve() == ROOT and metadata["version"] == 1,
            "Benchmark metadata names a different Cargo workspace")
    packages = [package for package in metadata["packages"]
                if package["name"] == PACKAGE and package["id"] in metadata["workspace_members"]]
    require(len(packages) == 1, "Cargo did not declare the current benchmark package")
    package, = packages
    status, events = run_recorded(
        ["cargo", "build", "--locked", "--release", "-p", PACKAGE, "--no-default-features",
         "--features", "modbus", "--bin", BINARY, "--message-format=json-render-diagnostics", "-j", "2"],
        directory / "cargo-artifacts", timeout=1600,
    )
    require(status == 0, "The current SDK mapping benchmark did not build")
    outputs = [json.loads(line) for line in events.read_bytes().splitlines()]
    require(bool(outputs) and outputs[-1] == {"reason": "build-finished", "success": True},
            "Cargo did not report a successful benchmark build")
    matches = {Path(row["executable"]) for row in outputs
               if row.get("reason") == "compiler-artifact" and row["package_id"] == package["id"]
               and row.get("executable") and row["target"]["name"] == BINARY
               and row["target"]["kind"] == ["bin"] and row["features"] == ["modbus"]
               and not row["profile"]["test"]}
    require(len(matches) == 1, "Cargo omitted or repeated the selected SDK mapping benchmark")
    executable, = (path.resolve(strict=True) for path in matches)
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve(strict=True)
    require(target in executable.parents and executable.parent.name == "release",
            "Mapping benchmark escaped the Release target directory")
    return executable, events


def measurement_timeout():
    """Include both bounded builds and every registered Modbus round."""
    if not all(os.environ.get(key) for key in (PEER_ENV, VALIDATOR_ENV)):
        return 0
    registry = read_json(REGISTRY)
    pairs = registry["comparison"]["minimum_pairs"]
    preparation = 0 if os.environ.get(collection_prepare.RECEIPT_ENV) else (
        2 * BUILD_TIMEOUT_SECONDS + 2 * pairs * PREPARATION_TIMEOUT_SECONDS)
    mapping = (2 * BUILD_TIMEOUT_SECONDS +
               2 * len(registry["workloads"][MAPPING_SCOPE]["points"]) * pairs * MAPPING_TIMEOUT_SECONDS)
    delivery = 2 * BUILD_TIMEOUT_SECONDS + 2 * len(delivery_shapes(registry)) * pairs * DELIVERY_TIMEOUT_SECONDS
    monitor = (2 * BUILD_TIMEOUT_SECONDS +
               2 * len(registry["workloads"][MONITOR_SCOPE]["subscribers"]) * pairs * MONITOR_TIMEOUT_SECONDS)
    snapshot = 2 * BUILD_TIMEOUT_SECONDS + 2 * pairs * SNAPSHOT_TIMEOUT_SECONDS
    zero = 2 * BUILD_TIMEOUT_SECONDS + 2 * (len(SCALES) + 1) * pairs * ROUND_TIMEOUT_SECONDS
    native_abi = 2 * BUILD_TIMEOUT_SECONDS + 2 * pairs * ROUND_TIMEOUT_SECONDS
    dirty = 2 * BUILD_TIMEOUT_SECONDS + 2 * (len(dirty_shapes(registry)) + 1) * pairs * ROUND_TIMEOUT_SECONDS
    return zero + preparation + mapping + delivery + monitor + snapshot + native_abi + dirty


def live_zero_rules(directory, registry, sources, *, suite="foundation"):
    """Collect current pairs from the actual standalone Modbus peer and release hosts."""
    peer = os.environ.get(PEER_ENV)
    validator = os.environ.get(VALIDATOR_ENV)
    missing = [key for key, value in ((PEER_ENV, peer), (VALIDATOR_ENV, validator)) if not value]
    if missing:
        return None, ["zero_rules needs the registered executables at " + ", ".join(missing)]
    required = registry["comparison"]["minimum_pairs"]
    try:
        retained = os.environ.get(ZERO_REUSE_ENV)
        require(not retained or suite == "foundation", "lifecycle requires current zero-rule windows at every scale")
        selected = (1000, 10_000) if retained else None
        result = paired_observations(directory / ZERO_DIRECTORY, registry, Path(peer), Path(validator),
                                     selected, required, suite=suite)
        ready = retained and len(result["scales"]) == len(selected) and all(
            row["thermally_matched_pairs"] >= required and row["comparison"]["meets_minimum_throughput"] is True
            for row in result["scales"]
        )
        if result["complete"] or ready:
            receipt = directory / ZERO_RECEIPT
            copyfile(directory / ZERO_DIRECTORY / ZERO_RECEIPT, receipt)
            if ready:
                index = read_json(receipt)
                index["retained_100000"] = str(inside(retained))
                receipt.write_text(json.dumps(index))
                combined = verify_zero_rules(receipt, registry, sources, suite=suite)
                require(combined["scales"][:len(selected)] == result["scales"],
                        "Current zero-rule scopes differ from their independently replayed observations")
                result = combined
            else:
                require(result == verify_zero_rules(receipt, registry, sources, suite=suite),
                        "Zero-rule report differs from independently replayed observations")
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        return None, [f"zero_rules capture failed: {error}"]
    remaining = []
    for scope in result["scales"]:
        points = scope["points"]
        observed = scope["thermally_matched_pairs"]
        if observed < required:
            remaining.append(f"zero_rules/{points} points: {observed}/{required} paired windows with matching thermal observations")
            for pair in scope["pairs"]:
                for role, outcome in pair["measured"].items():
                    if outcome["state"] == "FAILED":
                        remaining.append(f"zero_rules/{points} points pair {pair['pair']} {role}: {outcome['detail']}")
        elif scope["comparison"]["meets_minimum_throughput"] is not True:
            limit = registry["comparison"]["throughput_retained_percent_minimum"]
            ratio = scope["comparison"]["throughput_ratio"]
            original_guard_failed = scope.get("original_rate_guard", {}).get("meets_minimum") is False
            if original_guard_failed:
                floor = scope["original_rate_guard"]["minimum_candidate_points_per_second"]
                actual = scope["pair_medians"]["candidate"]["median_points_per_second"]
                remaining.append(f"zero_rules/{points} points: candidate {actual:.2f} points/s below "
                                 f"the original-observed safeguard {floor:.2f} points/s")
            if not original_guard_failed or ratio < limit / 100:
                remaining.append(f"zero_rules/{points} points: throughput retention {ratio:.2%} below {limit}%")
    return result, remaining


def live_mapping(directory, registry, sources):
    """Measure and qualify the real dynamic mapping path separately from the SDK component."""
    missing = [key for key in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(key)]
    if missing:
        return None, ["mapped_json needs the registered executables at " + ", ".join(missing)]
    try:
        result = paired_mapping(directory / MAPPING_DIRECTORY, registry,
                                Path(os.environ[PEER_ENV]).resolve(strict=True),
                                Path(os.environ[VALIDATOR_ENV]).resolve(strict=True))
        if result["complete"]:
            require(result == verify_mapping(directory / MAPPING_RECEIPT, registry, sources),
                    "Mapped JSON report differs from its independently replayed input")
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        return None, [f"mapped_json capture failed: {error}"]
    remaining = []
    for scope in result["scales"]:
        if scope["complete"]:
            continue
        points, count = scope["points"], scope["thermally_matched_pairs"]
        required = registry["comparison"]["minimum_pairs"]
        remaining.append(f"mapped_json/{points} points: {count}/{required} comparable pairs"
                         f" and throughput ratio {scope['throughput_ratio']}")
        for pair in scope["pairs"]:
            for role, outcome in pair["results"].items():
                if outcome["state"] != "PASSED":
                    remaining.append(f"mapped_json/{points} points pair {pair['pair']} {role}: {outcome['detail']}")
    missing_scales = set(registry["workloads"][MAPPING_SCOPE]["points"]) - {row["points"] for row in result["scales"]}
    if missing_scales:
        remaining.append(f"Unmeasured mapped_json scales: {sorted(missing_scales)}")
    return result, remaining


def live_delivery(directory, registry, sources):
    """Measure the registered delivery shapes and verify the original actor and MQTT traces."""
    missing = [key for key in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(key)]
    if missing:
        return None, {scope: [f"{scope} needs the registered executables at " + ", ".join(missing)]
                      for scope in DELIVERY_SCOPES}
    try:
        result = paired_delivery(directory / DELIVERY_DIRECTORY, registry,
                                 Path(os.environ[PEER_ENV]).resolve(strict=True),
                                 Path(os.environ[VALIDATOR_ENV]).resolve(strict=True))
        if result["complete"]:
            require(result == verify_delivery(directory / DELIVERY_RECEIPT, registry, sources),
                    "Delivery report differs from its independently replayed observations")
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        return None, {scope: [f"{scope} capture failed: {error}"] for scope in DELIVERY_SCOPES}
    remaining = {scope: [] for scope in DELIVERY_SCOPES}
    required = registry["comparison"]["minimum_pairs"]
    measured = {(item["scope"], item["destinations"]) for item in result["observations"]}
    for shape in delivery_shapes(registry):
        coordinate = shape["scope"], shape["destinations"]
        if coordinate not in measured:
            remaining[coordinate[0]].append(f"{coordinate[0]}/{coordinate[1]} destinations: unmeasured")
    for shape in result["observations"]:
        if shape["complete"]:
            continue
        scope, destinations = shape["scope"], shape["destinations"]
        label = f"{scope}/{destinations} destinations"
        remaining[scope].append(f"{label}: {shape['thermally_matched_pairs']}/{required} comparable pairs"
                                f" and throughput ratio {shape['throughput_ratio']}")
        for pair in shape["pairs"]:
            for role, outcome in pair["results"].items():
                if outcome["state"] != "PASSED":
                    remaining[scope].append(f"{label} pair {pair['pair']} {role}: {outcome['detail']}")
    return result, remaining


def live_monitor(directory, registry, sources):
    """Measure original authenticated monitor transports against the registered subscriber matrix."""
    missing = [key for key in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(key)]
    if missing:
        return None, ["websocket needs the registered executables at " + ", ".join(missing)]
    try:
        result = paired_monitor(directory / MONITOR_DIRECTORY, registry,
                                Path(os.environ[PEER_ENV]).resolve(strict=True),
                                Path(os.environ[VALIDATOR_ENV]).resolve(strict=True))
        if result["complete"]:
            require(result == verify_monitor(directory / MONITOR_RECEIPT, registry, sources),
                    "Monitor report differs from its independently replayed observations")
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        return None, [f"websocket capture failed: {error}"]
    missing = set(registry["workloads"][MONITOR_SCOPE]["subscribers"]) - {row["subscribers"] for row in result["scales"]}
    remaining = [f"websocket/{count} subscribers: unmeasured" for count in sorted(missing)]
    required = registry["comparison"]["minimum_pairs"]
    for row in result["scales"]:
        if row["complete"]:
            continue
        label = f"websocket/{row['subscribers']} subscribers"
        remaining.append(f"{label}: {row['thermally_matched_pairs']}/{required} comparable pairs"
                         f" and throughput ratio {row['throughput_ratio']}")
        for pair in row["pairs"]:
            for role, outcome in pair["results"].items():
                if outcome["state"] != "PASSED":
                    remaining.append(f"{label} pair {pair['pair']} {role}: {outcome['detail']}")
    return result, remaining


def live_snapshot(directory, registry, sources):
    """Qualify the actual two-device common publication and retained reader."""
    missing = [key for key in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(key)]
    if missing:
        return None, ["snapshot needs the registered executables at " + ", ".join(missing)]
    try:
        result = paired_snapshot(directory / SNAPSHOT_DIRECTORY, registry,
                                 Path(os.environ[PEER_ENV]).resolve(strict=True),
                                 Path(os.environ[VALIDATOR_ENV]).resolve(strict=True))
        if result["complete"]:
            require(result == verify_snapshot(directory / SNAPSHOT_RECEIPT, registry, sources),
                    "Snapshot report differs from its independently replayed observations")
            return result, []
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        return None, [f"snapshot capture failed: {error}"]
    remaining = [f"snapshot: {result['thermally_matched_pairs']}/{registry['comparison']['minimum_pairs']} "
                 f"comparable pairs and throughput ratio {result['throughput_ratio']}"]
    remaining.extend(f"snapshot pair {pair['pair']} {role}: {outcome['detail']}"
                     for pair in result["pairs"] for role, outcome in pair["results"].items()
                     if outcome["state"] != "PASSED")
    return result, remaining


def live_native_abi(directory, registry, sources):
    """Qualify the real native entry and callback counts, output charges and final release."""
    missing = [key for key in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(key)]
    if missing:
        return None, ["native_abi needs the registered executables at " + ", ".join(missing)]
    try:
        result = paired_native_abi(directory / NATIVE_ABI_DIRECTORY, registry,
                                   Path(os.environ[PEER_ENV]).resolve(strict=True),
                                   Path(os.environ[VALIDATOR_ENV]).resolve(strict=True))
        if result["complete"]:
            require(result == verify_native_abi(directory / NATIVE_ABI_RECEIPT, registry, sources),
                    "Native ABI report differs from its independently replayed observations")
            return result, []
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        return None, [f"native_abi capture failed: {error}"]
    remaining = [f"native_abi: {result['thermally_matched_pairs']}/{registry['comparison']['minimum_pairs']} "
                 f"comparable pairs and throughput ratio {result['throughput_ratio']}"]
    remaining.extend(f"native_abi pair {pair['pair']} {role}: {outcome['detail']}"
                     for pair in result["pairs"] for role, outcome in pair["results"].items()
                     if outcome["state"] != "PASSED")
    return result, remaining


def live_dirty(directory, registry, sources, *, suite="foundation"):
    """Qualify the real changed identities and ready scans at the approved coordinates."""
    missing = [key for key in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(key)]
    if missing:
        detail = "change-only workloads need the registered executables at " + ", ".join(missing)
        return None, {scope: [detail] for scope in DIRTY_SCOPES}
    try:
        retained = os.environ.get(FIXED_REUSE_ENV)
        require(not retained or suite == "foundation", "lifecycle requires current fixed-change windows")
        selected = [shape for shape in dirty_shapes(registry) if shape["scope"] == "sparse_dirty"] if retained else None
        result = paired_dirty(directory / DIRTY_DIRECTORY, registry,
                              Path(os.environ[PEER_ENV]).resolve(strict=True),
                              Path(os.environ[VALIDATOR_ENV]).resolve(strict=True), selected=selected, suite=suite)
        receipt = directory / DIRTY_RECEIPT
        if retained and len(result["observations"]) == len(selected) and all(
            complete_observation(row, registry["comparison"]["minimum_pairs"]) for row in result["observations"]
        ):
            index = read_json(receipt)
            index["retained_fixed"] = str(inside(retained))
            receipt.write_text(json.dumps(index))
            result = verify_dirty_pairs(receipt, registry, sources, suite=suite)
        elif result["complete"]:
            require(result == verify_dirty_pairs(directory / DIRTY_RECEIPT, registry, sources, suite=suite),
                    "The dirty report differs from its independently replayed observations")
        if result["complete"]:
            return result, {scope: [] for scope in DIRTY_SCOPES}
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        return None, {scope: [f"{scope} capture failed: {error}"] for scope in DIRTY_SCOPES}
    remaining = {scope: [] for scope in DIRTY_SCOPES}
    observed = {(row["scope"], row["points"], row["changed"]): row for row in result["observations"]}
    for shape in dirty_shapes(registry):
        scope, points, changed = shape["scope"], shape["points"], shape["changed"]
        label = f"{scope}/{points} points and {changed} changed"
        row = observed.get((scope, points, changed))
        if row is None:
            remaining[scope].append(f"{label}: no terminal result")
            continue
        if row["complete"]:
            continue
        if row.get("baseline_status") == "limited":
            remaining[scope].append(f"{label}: {row['successful_candidate_rounds']}/"
                                    f"{registry['comparison']['minimum_pairs']} valid candidate rounds")
            remaining[scope].extend(f"{label} round {sample['round']}: {outcome['detail']}"
                                    for sample in row["candidate_rounds"] for outcome in sample["results"].values()
                                    if outcome["state"] != "PASSED")
            continue
        remaining[scope].append(f"{label}: {row['thermally_matched_pairs']}/{registry['comparison']['minimum_pairs']} "
                                f"comparable pairs, commit ratio {row['throughput_ratio']}, "
                                f"MQTT confirmation ratio {row['confirmed_throughput_ratio']}")
        remaining[scope].extend(f"{label} pair {pair['pair']} {role}: {outcome['detail']}"
                                for pair in row["pairs"] for role, outcome in pair["results"].items()
                                if outcome["state"] != "PASSED")
    return result, remaining


def worker(directory, *, suite="foundation"):
    """Measure the registered dynamic-host workload matrix for the named product stage."""
    require(suite in ("foundation", "lifecycle"), "Unknown performance stage")
    registry = read_json(REGISTRY)
    before = checkout_identity()
    required = command_inputs("performance")
    if suite == "lifecycle":
        required = set(required) | {
            ROOT / "ng-gateway-xtask/verification/system/verify_lifecycle.py",
            LIFECYCLE_CANCELLATION_POLICY, RESUME_SCRIPT,
        }
    sources = workspace_inputs(directory / "source-tree-before", required)
    bindings = evaluate("bindings")["sha256"]
    if origin := os.environ.get(RESUME_ENV):
        require(suite == "lifecycle", "Only lifecycle can resume a failed 1,000/100 cohort")
        require(not any(os.environ.get(name) for name in (
            RECEIPT_ENV, ZERO_REUSE_ENV, FIXED_REUSE_ENV, collection_prepare.RECEIPT_ENV,
        )), "A lifecycle continuation must use a single original outer batch")
        sys.path.insert(0, str(RESUME_SCRIPT.parent))
        from resume_comparison import run_resume

        return run_resume(directory, origin, registry, sources, required, bindings, trials)
    executable, events = binary_artifact(directory)
    binary_sha = digest(executable)
    status, measurement = run_recorded([str(executable)], directory / "mapping-samples")
    require(status == 0, "The SDK mapping benchmark failed its actual output checks")
    summaries = trials(measurement)
    require(binary_sha == digest(executable)
            and sources == workspace_inputs(directory / "source-tree-after", required)
            and bindings == evaluate("bindings")["sha256"],
            "SDK mapping performance inputs changed during measurement")
    items, _ = evaluate("source_observations", gate="performance", observed={})
    index = os.environ.get(RECEIPT_ENV)
    paired = None
    live, zero_remaining = live_zero_rules(directory, registry, sources, suite=suite)
    if index and not os.environ.get(PEER_ENV):
        paired = verify_pairs(index, registry, sources)
    preparation = None
    preparation_input = os.environ.get(collection_prepare.RECEIPT_ENV)
    preparation_failure = None
    try:
        local = directory / collection_prepare.LOCAL_RECEIPT
        if preparation_input:
            origin = inside(preparation_input)
            require(origin.stat().st_size <= MAXIMUM_LOG_BYTES, "Preparation index exceeds its size limit")
            copyfile(origin, local)
            preparation = collection_prepare.verify_preparation_pairs(local, registry, sources=sources, full=True)
        elif all(os.environ.get(key) for key in (PEER_ENV, VALIDATOR_ENV)):
            preparation, receipt = paired_preparation(directory / "collection-preparation", registry,
                                                       Path(os.environ[PEER_ENV]), Path(os.environ[VALIDATOR_ENV]))
            copyfile(receipt, local)
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as failure:
        preparation_failure = str(failure).replace(str(directory) + "/", "")
    mapping, mapping_remaining = live_mapping(directory, registry, sources)
    delivery, delivery_remaining = live_delivery(directory, registry, sources)
    monitor, monitor_remaining = live_monitor(directory, registry, sources)
    snapshot, snapshot_remaining = live_snapshot(directory, registry, sources)
    native_abi, native_abi_remaining = live_native_abi(directory, registry, sources)
    dirty, dirty_remaining = live_dirty(directory, registry, sources, suite=suite)
    remaining = []
    for workload in registry["workloads"]:
        if workload == "zero_rules" and paired is not None:
            remaining.append("zero_rules needs current paired observations at 10,000 and 100,000 points")
        elif workload == "zero_rules":
            remaining.extend(zero_remaining)
        elif workload == MAPPING_SCOPE:
            remaining.extend(mapping_remaining)
        elif workload in DELIVERY_SCOPES:
            remaining.extend(delivery_remaining[workload])
        elif workload == MONITOR_SCOPE:
            remaining.extend(monitor_remaining)
        elif workload == SNAPSHOT_SCOPE:
            remaining.extend(snapshot_remaining)
        elif workload == NATIVE_ABI_SCOPE:
            remaining.extend(native_abi_remaining)
        elif workload in DIRTY_SCOPES:
            remaining.extend(dirty_remaining[workload])
        elif workload == collection_prepare.SCOPE and preparation_failure:
            remaining.append(f"collection_prepare: {preparation_failure}")
        elif workload == collection_prepare.SCOPE and preparation is not None:
            if not preparation["complete"]:
                remaining.append(f"collection_prepare has {preparation['thermally_matched_pairs']} comparable pairs"
                                 f" and throughput ratio {preparation['throughput_ratio']}")
        else:
            remaining.append(f"Missing complete paired observations for {workload}")
    require(sources == workspace_inputs(directory / "source-tree-completed", required)
            and bindings == evaluate("bindings")["sha256"], "Current performance inputs changed during paired observations")
    if suite == "lifecycle" and dirty is not None:
        for row in dirty["observations"]:
            if row["scope"] == "fixed_dirty" and row.get("baseline_status") != "limited":
                if row.get("meets_minimum_confirmed_throughput") is not True:
                    decision = row.get("mqtt_confirmation_policy")
                    detail = (f"{decision['verdict']}, floor {decision['minimum_percent']}%, "
                              f"target {decision['target_percent']}%, "
                              f"{decision['pairs_at_minimum']}/{decision['matched_pairs']} pairs at floor"
                              if decision else "missing decision")
                    remaining.append(f"fixed_dirty {row['points']}/{row['changed']}: MQTT confirmation {detail}")
    from performance.matrix import measured_round
    results = {"zero_rules": live, "collection_prepare": preparation, "mapped_json": mapping,
               "delivery": delivery, "websocket": monitor, "snapshot": snapshot, "native_abi": native_abi, "dirty": dirty}
    results = {key: compact_performance(value, round_projection=measured_round) for key, value in results.items()}
    workloads = []
    if not remaining:
        try:
            workloads = evaluate("gateway_coverage", suite=suite, results=results)
        except (OSError, ValueError, subprocess.SubprocessError) as failure:
            remaining.append(f"Gateway comparison: {failure}")
    coverage = "incomplete" if remaining else "complete"
    measured = checkout_identity()
    require(measured == before, "Checkout changed during the gateway measurement")
    retain_summary(ROOT / "target" / f"{suite}-performance/gateway", {
        "domain": suite, "suite": "gateway", "coverage": coverage, "remaining": remaining,
        "checkout": measured, "cargo_lock_sha256": sources["Cargo.lock"], "profile": "release",
        "artifact_sha256": binary_sha, "cargo_events_sha256": digest(events), "workloads": workloads,
        "source_sha256": source_identity(sources), "host_measurements": results,
    })
    if coverage == "complete":
        receipts = {
            ZERO_SCOPE: ZERO_RECEIPT, collection_prepare.SCOPE: collection_prepare.LOCAL_RECEIPT,
            MAPPING_SCOPE: MAPPING_RECEIPT, MONITOR_SCOPE: MONITOR_RECEIPT,
            SNAPSHOT_SCOPE: SNAPSHOT_RECEIPT, NATIVE_ABI_SCOPE: NATIVE_ABI_RECEIPT,
            **dict.fromkeys(DELIVERY_SCOPES, DELIVERY_RECEIPT), **dict.fromkeys(DIRTY_SCOPES, DIRTY_RECEIPT),
        }
        require(set(receipts) == set(registry["workloads"]) and all((directory / name).is_file() for name in receipts.values()),
                "A registered performance workload is missing its current raw receipt")
        save(directory / "paired-measurements.json", {
            "candidate_source_sha256": source_identity(sources),
            "baseline_source_sha256": REFERENCE["freeze_sha256"], "profile": "release",
            "workloads": {scope: {"receipt": receipt} for scope, receipt in receipts.items()},
        })
    write_report(directory, {
        "suite": suite, "scope": "paired_dynamic_host", "coverage": coverage,
        "features": ["modbus"], "profile": "release", "artifact_sha256": binary_sha,
        "cargo_events_sha256": digest(events), "raw_measurements_sha256": digest(measurement),
        "inputs_sha256": sources, "measured_iterations": len(POINTS) * TRIALS * ITERATIONS,
        "trials": summaries,
        "source_bindings_sha256": bindings, "source_items": items,
        "paired_modbus": paired, "zero_rules": None if paired is None else paired["zero_rules"],
        "live_zero_rules": compact_performance(live),
        "collection_prepare": compact_performance(preparation), MAPPING_SCOPE: compact_performance(mapping),
        "delivery": compact_performance(delivery), MONITOR_SCOPE: compact_performance(monitor),
        SNAPSHOT_SCOPE: compact_performance(snapshot), NATIVE_ABI_SCOPE: compact_performance(native_abi),
        "dirty": compact_performance(dirty), "remaining": remaining,
    })
    print(f"SDK mapping produced {len(POINTS) * TRIALS * ITERATIONS} measured iterations")
    if paired is not None:
        print("Zero-rule ingress p99: " + json.dumps(paired["zero_rules"]["ingress_p99"], sort_keys=True))
    return int(bool(remaining))


def main():
    """Keep release performance open until the complete workload matrix is verified."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--contract", choices=("foundation", "lifecycle"), default="foundation")
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        if os.environ.get(RESUME_ENV):
            require(args.contract == "lifecycle" and os.environ.get(WORKER_ROOT_ENV),
                    "lifecycle continuation requires a new retained worker output directory")
        if args.contract == "lifecycle":
            # Reuse the single workspace target. See docs/architecture/build-artifacts.md.
            os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
        if args.worker:
            return worker(args.worker, suite=args.contract)
        registered = args.contract == "lifecycle"
        status, receipt = run_verifier(
            Path(__file__).resolve(), "lifecycle-performance" if registered else "performance",
            timeout=WORKER_TIMEOUT + measurement_timeout(),
            worker_args=("--contract", args.contract) if registered else ())
        if receipt is not None:
            print(f"Performance receipts: {receipt}")
        return status
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Performance verification failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
