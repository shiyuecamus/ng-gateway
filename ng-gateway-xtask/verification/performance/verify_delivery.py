#!/usr/bin/env python3.13
"""Run delivery Release performance workloads (1/4/16 sinks, 0/1/32/128 WS, D2 & compiled codecs)."""
import argparse
from collections import defaultdict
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
from performance.verify import REGISTRY, live_zero_rules, live_mapping, live_delivery, live_monitor, measurement_timeout
from execution import retain_summary, run_verifier
from performance.matrix import build_profilers, measure_host, profile_trial
from rust_cases import WORKER_TIMEOUT, write_report

RUNS = 5
SUMMARY_DIR = ROOT / "target/delivery-performance"

PROFILERS = [
    {
        "id": "northward",
        "package": "ng-gateway-core",
        "source": ROOT / "ng-gateway-core/tests/unit/northward/delivery_profile.rs",
        "case": "northward::performance_profile::delivery_northward_fanout_and_isolation_matrix",
        "prefix": "DELIVERY_NORTHWARD_JSON:",
        "expected_records": 8,
    },
    {
        "id": "codec",
        "package": "ng-gateway-northward-codec",
        "source": ROOT / "ng-gateway-northward-codec/tests/unit/encoding_profile.rs",
        "case": "payload::performance_profile::delivery_codec_and_d2_performance_matrix",
        "prefix": "DELIVERY_CODEC_JSON:",
        "expected_records": 6,
    },
    {
        "id": "ws",
        "package": "ng-gateway-web",
        "source": ROOT / "ng-gateway-web/tests/unit/api/boot/ws/monitor_profile.rs",
        "case": "api::boot::ws::performance_profile::delivery_ws_subscriber_matrix",
        "prefix": "DELIVERY_WS_JSON:",
        "expected_records": 9,
    },
]

def run_profiler_trials(directory, executables):
    """Collect each independent Release suite and its process resource consumption."""
    rows, process_metrics = [], defaultdict(list)
    for spec in PROFILERS:
        suite = spec["id"]
        for trial in range(1, RUNS + 1):
            captured, usage = profile_trial(directory, executables[suite], spec["case"], "delivery", suite, trial, spec["prefix"])
            require(len(captured) == spec["expected_records"], f"delivery/{suite} trial {trial}: wrong workload count")
            rows.extend({**row, "_suite": suite} for row in captured)
            process_metrics[suite].append(usage)
    return rows, process_metrics


def git_head():
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()


def worker(directory, components):
    required = command_inputs("performance") | {Path(__file__).resolve()}
    for spec in PROFILERS:
        required.add(spec["source"])
    checkout = evaluate("checkout")
    sources = workspace_inputs(directory / "source-tree", required)

    report = {
        "checkout": checkout,
        "suite": "components" if components else "gateway",
        "domain": "delivery",
        "git_head": git_head(),
        "cargo_lock_sha256": digest(ROOT / "Cargo.lock"),
        "toolchain": toolchain(),
        "profile": "measurement" if components else "release",
    }
    if components:
        executables, events = build_profilers(directory, "delivery", [spec["package"] for spec in PROFILERS])
        executable_digests = {pid: digest(path) for pid, path in executables.items()}
        raw_rows, process_metrics = run_profiler_trials(directory, executables)
        trials = {"domain": report["domain"], "rows": raw_rows, "processes": process_metrics}
        observed = evaluate("component_trials", **trials)
        failures = observed["failures"]
        require(checkout == evaluate("checkout") and executable_digests == {k: digest(v) for k, v in executables.items()},
                "delivery source or executables changed during verification")
        report.update({
            "profilers": {
                pid: {"executable": str(path), "sha256": executable_digests[pid]}
                for pid, path in executables.items()
            },
            "cargo_events_sha256": digest(events),
            "runs_per_coordinate": RUNS,
            "local_delivery_workloads_passed": not failures,
            "local_delivery_failures": failures,
            "measurements": observed["summary"], "process_cpu_and_rss": observed["usage"], "trials": trials,
        })
        remaining = failures
    else:
        registry = json.loads(REGISTRY.read_bytes())
        zero, zero_remaining = measure_host(directory, "zero", lambda d: live_zero_rules(d, registry, sources, suite="delivery"))
        delivery, delivery_remaining = measure_host(directory, "fanout", lambda d: live_delivery(d, registry, sources))
        monitor, monitor_remaining = measure_host(directory, "streams", lambda d: live_monitor(d, registry, sources))
        mapping, mapping_remaining = measure_host(directory, "mapping", lambda d: live_mapping(d, registry, sources))
        remaining = [*zero_remaining, *monitor_remaining, *mapping_remaining, *delivery_remaining]
        report.update({
            "host_measurements": {"zero_rules": zero, "delivery": delivery, "websocket": monitor, "mapped_json": mapping},
        })
    require(checkout == evaluate("checkout") and sources == workspace_inputs(directory / "source-tree-after", required),
            "Source changed during performance verification")
    if not components and not remaining:
        try:
            report["workloads"] = evaluate("gateway_coverage", qualification=True, suite=report["domain"], results=report["host_measurements"])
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
            "delivery-performance",
            timeout=WORKER_TIMEOUT + (2400 if args.components else measurement_timeout()),
            worker_args=("--components" if args.components else "--gateway",),
        )
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"delivery performance verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
