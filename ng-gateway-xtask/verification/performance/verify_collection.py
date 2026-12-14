#!/usr/bin/env python3.13
"""Run collection Release performance workloads and optional paired zero-rule verification."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(DIRECTORY.parent))

from build_receipt import toolchain, workspace_inputs
from evidence import evaluate, ROOT, digest, require
from command_receipt import command_inputs
from execution import retain_summary, run_recorded, run_verifier
from performance.observe_zero_rules import PEER_ENV, VALIDATOR_ENV
from performance.verify import REGISTRY, live_zero_rules, live_native_abi, live_dirty, live_snapshot, measurement_timeout
from performance.observe_preparation import paired_preparation
from performance.observe_zero_rules import build, measured_environment
from checkout import checkout_identity
from performance.matrix import STATE_COORDINATES, measure_host, profile_trial, state_coordinate, summarize, validate_trials
from rust_cases import WORKER_TIMEOUT, write_report

PROFILE_SOURCE = ROOT / "ng-gateway-core/tests/unit/southward/state_and_dirty_profile.rs"
PROFILE_CASE = "southward::state::performance_profile::collection_state_and_dirty_performance_matrix"
RUNS = 5
RECORD_PREFIX = "COLLECTION_PERF_JSON:"
SUMMARY_DIR = ROOT / "target/collection-performance"


def build_release_profiler(directory):
    """Build the Release ng-gateway-core test binary reusing the single workspace target."""
    status, events = run_recorded(
        [
            "cargo",
            "test",
            "--locked",
            "--offline",
            "--profile", "measurement",
            "-j",
            "2",
            "-p",
            "ng-gateway-core",
            "--lib",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        directory / "cargo-build-collection-profiler",
        environment=measured_environment(os.environ), timeout=1800,
    )
    require(status == 0, f"Release ng-gateway-core profiler build failed (exit {status})")
    matches = []
    for line in events.read_bytes().splitlines():
        if not line.startswith(b"{"):
            continue
        row = json.loads(line)
        if (
            row.get("reason") == "compiler-artifact"
            and row.get("target", {}).get("name") in ("ng-gateway-core", "ng_gateway_core")
            and "lib" in row.get("target", {}).get("kind", [])
            and row.get("profile", {}).get("test") is True
            and row.get("executable")
        ):
            matches.append(Path(row["executable"]).resolve(strict=True))
    require(len(matches) == 1, f"Expected 1 ng-gateway-core test executable, got {len(matches)}")
    return matches[0], events


def run_profile_trials(directory, executable):
    """Measure all registered state workloads and their actual CPU and peak resident memory."""
    rows, process_metrics = [], []
    for trial in range(1, RUNS + 1):
        captured, usage = profile_trial(directory, executable, PROFILE_CASE, "collection", "state", trial, RECORD_PREFIX)
        require(len(captured) == len(STATE_COORDINATES), f"collection/state trial {trial}: wrong workload count")
        rows.extend(captured)
        process_metrics.append(usage)
    return rows, process_metrics


def aggregate_and_verify(rows):
    """Compute 5-run medians and evaluate hard collection scaling, CoW, and billing bounds."""
    validate_trials(rows, STATE_COORDINATES, state_coordinate, RUNS)
    result = summarize("collection", rows, {})
    return result["summary"], result["failures"]


def git_head():
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()


def allocator_witness(directory, executable):
    """Exercise real callback allocation in the measurement image only."""
    from architecture.native_test_cases import MODBUS_COLLECTION_CASE

    trace = directory / "preparation-image.tsv"
    products, _ = build(directory / "measurement-images", ROOT, os.environ, features=())
    image = products["image"]
    env = {**os.environ, "NG_TEST_MODBUS_IMAGE": image["path"], "NG_MEASURE_COLLECTION_IMAGE_TSV": str(trace)}
    status, output = run_recorded(
        [str(executable), MODBUS_COLLECTION_CASE, "--ignored", "--exact", "--show-output", "--test-threads=1"],
        directory / "image-allocator", cwd=ROOT / "ng-gateway-core", environment=env, timeout=180)
    require(status == 0 and evaluate("case", path=str(output), name=MODBUS_COLLECTION_CASE)
            and b"OBSERVED_NATIVE_IMAGE_ALLOCATIONS\t" in output.read_bytes()
            and trace.is_file() and trace.stat().st_size > 0 and digest(Path(image["path"])) == image["sha256"],
            "The instrumented Modbus image did not attest its callback allocations")
    return {"case": MODBUS_COLLECTION_CASE, "image_sha256": image["sha256"], "trace_sha256": digest(trace),
            "output_sha256": digest(output)}


def worker(directory, components):
    required = command_inputs("performance") | {PROFILE_SOURCE, Path(__file__).resolve()}
    checkout = checkout_identity()
    sources = workspace_inputs(directory / "source-tree", required)
    report = {
        "checkout": checkout,
        "suite": "components" if components else "gateway",
        "domain": "collection",
        "git_head": git_head(),
        "cargo_lock_sha256": digest(ROOT / "Cargo.lock"),
        "toolchain": toolchain(),
        "profile": "release",
    }
    if components:
        executable, events = build_release_profiler(directory)
        executable_sha = digest(executable)
        report["allocator_witness"] = allocator_witness(directory, executable)
        raw_rows, process_metrics = run_profile_trials(directory, executable)
        summary, failures = aggregate_and_verify(raw_rows)

        require(checkout == checkout_identity() and executable_sha == digest(executable),
                "collection source or executable changed during verification")
        report.update({
            "profiler_executable": str(executable),
            "profiler_sha256": executable_sha,
            "cargo_events_sha256": digest(events),
            "runs_per_coordinate": RUNS,
            "local_collection_workloads_passed": not failures,
            "local_collection_failures": failures,
            "measurements": summary,
            "process_usage": {"state": process_metrics},
        })
        remaining = failures
    else:
        registry = json.loads(REGISTRY.read_bytes())
        paired_zero = None
        paired_remaining = []
        if os.environ.get(PEER_ENV) and os.environ.get(VALIDATOR_ENV):
            paired_zero, paired_remaining = measure_host(directory, "zero", lambda d: live_zero_rules(d, registry, sources, suite="collection"))
        else:
            missing = [k for k in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(k)]
            paired_remaining = [f"zero_rules paired 5x requires host executables at {', '.join(missing)}"]

        native, native_remaining = measure_host(directory, "abi", lambda d: live_native_abi(d, registry, sources))
        snapshot, snapshot_remaining = measure_host(directory, "snapshot", lambda d: live_snapshot(d, registry, sources))
        dirty, dirty_remaining = measure_host(directory, "dirty", lambda d: live_dirty(d, registry, sources, suite="collection"))
        def prepare(d):
            try:
                peer, validator = Path(os.environ[PEER_ENV]), Path(os.environ[VALIDATOR_ENV])
                result, _ = paired_preparation(d / "collection-preparation", registry, peer, validator)
                failures = [name for name in ("minimum_pairs_met", "meets_minimum_throughput", "zero_failed_phases",
                                               "allocator_counters_complete") if result[name] is not True]
                require(result["complete"] == (not failures), "Inconsistent collection preparation verdict")
                return result, [f"collection_prepare: {name}" for name in failures]
            except (OSError, KeyError, ValueError, TypeError, subprocess.SubprocessError) as error:
                return None, [f"collection_prepare: {error}"]
        preparation, preparation_remaining = measure_host(directory, "prepare", prepare)
        remaining = [*paired_remaining, *native_remaining, *dirty_remaining, *snapshot_remaining, *preparation_remaining]
        report.update({
            "host_measurements": {"zero_rules": paired_zero, "native_abi": native, "dirty": dirty, "snapshot": snapshot, "collection_prepare": preparation},
        })
    require(checkout == checkout_identity() and sources == workspace_inputs(directory / "source-tree-after", required),
            "Source changed during performance verification")
    if not components and not remaining:
        try:
            report["workloads"] = evaluate("gateway_coverage", suite=report["domain"], results=report["host_measurements"])
        except (ValueError, OSError, subprocess.SubprocessError) as failure:
            remaining.append(f"Gateway comparison: {failure}")
    report.update(coverage="incomplete" if remaining else "complete", remaining=remaining)
    write_report(directory, report)
    current = retain_summary(SUMMARY_DIR / report["suite"], report)
    print(f"{report['domain']} {report['suite']}: {report['coverage']}; summary={current}")
    return 1 if remaining else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--components", action="store_true")
    mode.add_argument("--gateway", action="store_true")
    args = parser.parse_args()
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    try:
        if args.worker:
            return worker(args.worker, args.components)
        status, _ = run_verifier(
            Path(__file__).resolve(),
            "collection-performance",
            timeout=WORKER_TIMEOUT + (2400 if args.components else measurement_timeout()),
            worker_args=("--components" if args.components else "--gateway",),
        )
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"collection performance verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
