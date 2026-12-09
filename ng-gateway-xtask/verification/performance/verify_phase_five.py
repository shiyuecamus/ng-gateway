#!/usr/bin/env python3.13
"""Run Phase-05 Release performance workloads and optional paired zero-rule verification."""
import argparse
from collections import defaultdict
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import sys

DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(DIRECTORY.parent))

from build_receipt import toolchain, workspace_inputs
from check import ROOT, digest, require
from execution import run_recorded, run_verifier
from performance.observe_zero_rules import PEER_ENV, VALIDATOR_ENV
from performance.verify import REGISTRY, live_zero_rules
from performance.phase_matrix import STATE_COORDINATES, checkout_identity, state_coordinate, validate_trials
from rust_cases import WORKER_TIMEOUT, write_report

PLAN = ROOT / "docs/architecture-refactor/phases/phase-05-collection-and-state.md"
PROFILE_SOURCE = ROOT / "ng-gateway-core/tests/unit/southward/p05_performance_profile.rs"
PROFILE_CASE = "southward::state::performance_profile::p05_state_and_dirty_performance_matrix"
RUNS = 5
RECORD_PREFIX = "P05_PERF_JSON:"
SUMMARY_DIR = ROOT / "target/p05-performance"


def build_release_profiler(directory):
    """Build the Release ng-gateway-core test binary reusing the single workspace target."""
    status, events = run_recorded(
        [
            "cargo",
            "test",
            "--locked",
            "--offline",
            "--release",
            "-j",
            "2",
            "-p",
            "ng-gateway-core",
            "--lib",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        directory / "cargo-build-p05-profiler",
        timeout=1800,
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
    """Execute 5 independent Release trials and validate all Phase-05 scaling and leak bounds."""
    rows = []
    for run_idx in range(1, RUNS + 1):
        env = {**os.environ, "NG_P05_PERF_RUN": str(run_idx)}
        stdout_path = directory / f"run-{run_idx}.stdout"
        stderr_path = directory / f"run-{run_idx}.stderr"
        with stdout_path.open("wb") as out, stderr_path.open("wb") as err:
            proc = subprocess.run(
                [str(executable), "--exact", PROFILE_CASE, "--ignored", "--nocapture"],
                cwd=ROOT,
                env=env,
                stdout=out,
                stderr=err,
                timeout=300,
                check=False,
            )
        require(proc.returncode == 0, f"Phase-05 performance run {run_idx} failed (exit {proc.returncode})")
        parsed = 0
        for line in stdout_path.read_text().splitlines():
            if line.startswith(RECORD_PREFIX):
                row = json.loads(line[len(RECORD_PREFIX) :])
                require(row.get("run") == run_idx, f"Profiler returned the wrong trial for run {run_idx}")
                rows.append(row)
                parsed += 1
        require(parsed == 13, f"Run {run_idx} emitted {parsed} records, expected 13")
    return rows


def aggregate_and_verify(rows):
    """Compute 5-run medians and evaluate hard Phase-05 scaling, CoW, and billing bounds."""
    validate_trials(rows, STATE_COORDINATES, state_coordinate, RUNS)
    grouped = defaultdict(list)
    for row in rows:
        coord = state_coordinate(row)
        grouped[coord].append(row)

    summary = []
    failures = []
    by_scale_devices = {}
    by_scale_points = {}
    by_shape = {}

    for coord, samples in sorted(grouped.items(), key=lambda item: str(item[0])):
        workload = coord[0]
        if len(samples) != RUNS:
            failures.append(f"{coord}: expected {RUNS} valid measurements, got {len(samples)}")
        entry = {
            "workload": workload,
            "runs": len(samples),
            "devices": coord[1],
            "points_per_device": coord[2],
            "dirty_points": coord[3],
            "payload_bytes": coord[4],
            "median_p50_ns": int(median(s["p50_ns"] for s in samples)),
            "median_p95_ns": int(median(s["p95_ns"] for s in samples)),
            "median_p99_ns": int(median(s["p99_ns"] for s in samples)),
            "median_max_ns": int(median(s["max_ns"] for s in samples)),
            "median_ops_per_sec": round(median(s["ops_per_sec"] for s in samples), 2),
            "max_post_drop_leak_bytes": max(s["post_drop_leak_bytes"] for s in samples),
            "max_retained_bytes_peak": max(s["retained_bytes_peak"] for s in samples),
        }
        if "words_scanned_per_drain" in samples[0]:
            entry["max_words_scanned_per_drain"] = max(s["words_scanned_per_drain"] for s in samples)
        if "cow_copied_bytes_max" in samples[0]:
            entry["median_cow_copied_bytes"] = int(median(s["cow_copied_bytes_max"] for s in samples))
        if "torn_reads" in samples[0]:
            entry["total_torn_reads"] = sum(s["torn_reads"] for s in samples)
            entry["median_concurrent_reads"] = int(median(s["concurrent_reads"] for s in samples))

        if entry["max_post_drop_leak_bytes"] != 0:
            failures.append(f"{coord}: post-drop retained memory leak {entry['max_post_drop_leak_bytes']} B")

        if workload == "fixed_1_dirty_scale_devices":
            by_scale_devices[coord[1]] = entry
            if entry["max_words_scanned_per_drain"] > 3:
                failures.append(
                    f"fixed_1_dirty_scale_devices/{coord[1]}: scanned {entry['max_words_scanned_per_drain']} > 3"
                )
        elif workload == "fixed_1_dirty_scale_points":
            by_scale_points[coord[2]] = entry
            if entry["max_words_scanned_per_drain"] > 3:
                failures.append(
                    f"fixed_1_dirty_scale_points/{coord[2]}: scanned {entry['max_words_scanned_per_drain']} > 3"
                )
        elif workload in ("sparse_update", "full_page_update", "full_channel_update"):
            by_shape[workload] = entry
        elif workload == "config_churn_concurrent_readers":
            if entry["total_torn_reads"] != 0:
                failures.append(f"config_churn_concurrent_readers observed {entry['total_torn_reads']} torn reads")

        summary.append(entry)

    if 100 in by_scale_devices and 50_000 in by_scale_devices:
        growth = (
            by_scale_devices[50_000]["median_cow_copied_bytes"]
            - by_scale_devices[100]["median_cow_copied_bytes"]
        )
        if growth > 8192:
            failures.append(
                f"fixed_1_dirty_scale_devices CoW delta grew by {growth} B from 100 to 50,000 devices (> 8192 B)"
            )
    if "sparse_update" in by_shape and "full_page_update" in by_shape:
        if by_shape["full_page_update"]["median_cow_copied_bytes"] != by_shape["sparse_update"]["median_cow_copied_bytes"]:
            failures.append(
                "full_page_update copied more physical bytes per batch than single-slot sparse_update on the same page"
            )
    return summary, failures


def git_head():
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()


def worker(directory):
    required = {PLAN, PROFILE_SOURCE, Path(__file__).resolve(), ROOT / "Cargo.lock"}
    checkout = checkout_identity()
    sources = workspace_inputs(directory / "source-tree", required)
    executable, events = build_release_profiler(directory)
    executable_sha = digest(executable)
    raw_rows = run_profile_trials(directory, executable)
    summary, failures = aggregate_and_verify(raw_rows)

    registry = json.loads(REGISTRY.read_bytes())
    paired_zero = None
    paired_remaining = []
    if os.environ.get(PEER_ENV) and os.environ.get(VALIDATOR_ENV):
        paired_zero, paired_remaining = live_zero_rules(directory, registry, sources, phase="P01")
    else:
        missing = [k for k in (PEER_ENV, VALIDATOR_ENV) if not os.environ.get(k)]
        paired_remaining = [f"zero_rules paired 5x requires host executables at {', '.join(missing)}"]

    remaining = [*failures, *paired_remaining]
    require(checkout == checkout_identity() and executable_sha == digest(executable),
            "P05 source or executable changed during verification")
    report = {
        "checkout": checkout,
        "phase": "P05",
        "scope": "phase_five_release_performance",
        "git_head": git_head(),
        "cargo_lock_sha256": digest(ROOT / "Cargo.lock"),
        "toolchain": toolchain(),
        "profile": "release",
        "profiler_executable": str(executable),
        "profiler_sha256": executable_sha,
        "cargo_events_sha256": digest(events),
        "runs_per_coordinate": RUNS,
        "local_p05_workloads_passed": not failures,
        "local_p05_failures": failures,
        "measurements": summary,
        "paired_zero_rules": paired_zero,
        "paired_zero_rules_remaining": paired_remaining,
        "coverage": "incomplete" if remaining else "complete",
        "remaining": remaining,
    }
    write_report(directory, report)

    SUMMARY_DIR.mkdir(parents=True, exist_ok=True)
    current = SUMMARY_DIR / "current-summary.json"
    previous = SUMMARY_DIR / "previous-summary.json"
    if current.exists():
        previous.write_bytes(current.read_bytes())
    current.write_text(json.dumps(report, indent=2) + "\n")

    print(
        f"Phase-05 performance: {len(summary)} coordinates x {RUNS} runs; "
        f"local_failures={len(failures)}; paired_remaining={len(paired_remaining)}; "
        f"summary={current}"
    )
    return 1 if failures else (2 if paired_remaining else 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
    try:
        if args.worker:
            return worker(args.worker)
        status, _ = run_verifier(
            Path(__file__).resolve(),
            "phase-five-performance",
            timeout=WORKER_TIMEOUT + 2400,
        )
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"Phase-05 performance verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
