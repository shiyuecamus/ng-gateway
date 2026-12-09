#!/usr/bin/env python3.13
"""Run Phase-06 Release performance workloads (1/4/16 sinks, 0/1/32/128 WS, D2 & compiled codecs)."""
import argparse
from collections import defaultdict
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import sys

DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(DIRECTORY.parent))

from build_receipt import toolchain, workspace_inputs
from check import ROOT, digest, require
from execution import run_recorded, run_verifier
from performance.phase_matrix import DELIVERY_COORDINATES, checkout_identity, validate_trials
from rust_cases import WORKER_TIMEOUT, write_report

PLAN = ROOT / "docs/architecture-refactor/phases/phase-06-delivery-and-encoding.md"
RUNS = 5
SUMMARY_DIR = ROOT / "target/p06-performance"

PROFILERS = [
    {
        "id": "northward",
        "package": "ng-gateway-core",
        "target_names": ("ng-gateway-core", "ng_gateway_core"),
        "source": ROOT / "ng-gateway-core/tests/unit/northward/p06_performance_profile.rs",
        "case": "northward::performance_profile::p06_northward_fanout_and_isolation_matrix",
        "prefix": "P06_NORTHWARD_JSON:",
        "expected_records": 8,
    },
    {
        "id": "codec",
        "package": "ng-gateway-northward-codec",
        "target_names": ("ng-gateway-northward-codec", "ng_gateway_northward_codec"),
        "source": ROOT / "ng-gateway-northward-codec/tests/unit/p06_performance_profile.rs",
        "case": "payload::performance_profile::p06_codec_and_d2_performance_matrix",
        "prefix": "P06_CODEC_JSON:",
        "expected_records": 6,
    },
    {
        "id": "ws",
        "package": "ng-gateway-web",
        "target_names": ("ng-gateway-web", "ng_gateway_web"),
        "source": ROOT / "ng-gateway-web/tests/unit/api/boot/ws/p06_performance_profile.rs",
        "case": "api::boot::ws::performance_profile::p06_ws_subscriber_matrix",
        "prefix": "P06_WS_JSON:",
        "expected_records": 9,
    },
]

RSS_PATTERN = re.compile(r"^\s*(\d+)\s+maximum resident set size\b", re.MULTILINE)
TIME_PATTERN = re.compile(r"([0-9.]+)\s+real\s+([0-9.]+)\s+user\s+([0-9.]+)\s+sys")


def build_release_profilers(directory):
    """Build all three Release test binaries reusing the single workspace target."""
    cmd = [
        "cargo",
        "test",
        "--locked",
        "--offline",
        "--release",
        "-j",
        "2",
    ]
    for spec in PROFILERS:
        cmd.extend(["-p", spec["package"]])
    cmd.extend(["--lib", "--no-run", "--message-format=json-render-diagnostics"])

    status, events = run_recorded(
        cmd,
        directory / "cargo-build-p06-profilers",
        timeout=1800,
    )
    require(status == 0, f"Release P06 profiler build failed (exit {status})")

    found = {}
    for line in events.read_bytes().splitlines():
        if not line.startswith(b"{"):
            continue
        row = json.loads(line)
        if (
            row.get("reason") == "compiler-artifact"
            and "lib" in row.get("target", {}).get("kind", [])
            and row.get("profile", {}).get("test") is True
            and row.get("executable")
        ):
            name = row.get("target", {}).get("name")
            for spec in PROFILERS:
                if name in spec["target_names"]:
                    found[spec["id"]] = Path(row["executable"]).resolve(strict=True)
    require(
        len(found) == len(PROFILERS),
        f"Expected {len(PROFILERS)} Release P06 test executables, got {sorted(found)}",
    )
    return found, events


def parse_rusage(stderr_text):
    """Parse macOS `/usr/bin/time -l` user/sys CPU seconds and peak RSS bytes."""
    rss_match = RSS_PATTERN.search(stderr_text)
    time_match = TIME_PATTERN.search(stderr_text)
    peak_rss_bytes = int(rss_match.group(1)) if rss_match else None
    real_s = float(time_match.group(1)) if time_match else None
    user_s = float(time_match.group(2)) if time_match else None
    sys_s = float(time_match.group(3)) if time_match else None
    return {
        "real_s": real_s,
        "user_cpu_s": user_s,
        "sys_cpu_s": sys_s,
        "peak_rss_bytes": peak_rss_bytes,
    }


def run_profiler_trials(directory, executables):
    """Run 5 independent Release trials per profiler, recording JSON metrics and CPU/RSS."""
    rows = []
    process_metrics = defaultdict(list)
    use_time_l = Path("/usr/bin/time").is_file() and sys.platform == "darwin"

    for spec in PROFILERS:
        pid = spec["id"]
        exe = executables[pid]
        prefix = spec["prefix"]
        expected = spec["expected_records"]
        for run_idx in range(1, RUNS + 1):
            env = {**os.environ, "NG_P06_PERF_RUN": str(run_idx)}
            stdout_path = directory / f"{pid}-run-{run_idx}.stdout"
            stderr_path = directory / f"{pid}-run-{run_idx}.stderr"
            cmd = [str(exe), "--exact", spec["case"], "--ignored", "--nocapture"]
            if use_time_l:
                cmd = ["/usr/bin/time", "-l", *cmd]
            with stdout_path.open("wb") as out, stderr_path.open("wb") as err:
                proc = subprocess.run(
                    cmd,
                    cwd=ROOT,
                    env=env,
                    stdout=out,
                    stderr=err,
                    timeout=300,
                    check=False,
                )
            require(
                proc.returncode == 0,
                f"Phase-06 {pid} performance run {run_idx} failed (exit {proc.returncode})",
            )
            parsed = 0
            for line in stdout_path.read_text().splitlines():
                if line.startswith(prefix):
                    rec = json.loads(line[len(prefix) :])
                    require(rec.get("run") == run_idx, f"{pid} profiler returned the wrong trial for run {run_idx}")
                    rec["_suite"] = pid
                    rows.append(rec)
                    parsed += 1
            require(
                parsed == expected,
                f"Phase-06 {pid} run {run_idx} emitted {parsed} records, expected {expected}",
            )
            rusage = parse_rusage(stderr_path.read_text(errors="replace"))
            rusage["run"] = run_idx
            process_metrics[pid].append(rusage)

    return rows, process_metrics


def aggregate_and_verify(rows, process_metrics):
    """Compute 5-run medians and enforce all hard Phase-06 invariants."""
    validate_trials(rows, DELIVERY_COORDINATES, lambda row: (row.get("_suite"), row.get("workload")), RUNS)
    grouped = defaultdict(list)
    for row in rows:
        grouped[(row["_suite"], row["workload"])].append(row)

    summary = []
    failures = []

    for (suite, workload), samples in sorted(grouped.items()):
        if len(samples) != RUNS:
            failures.append(f"{suite}/{workload}: expected {RUNS} runs, got {len(samples)}")
            continue

        entry = {
            "suite": suite,
            "workload": workload,
            "runs": len(samples),

        }
        if "post_drop_leak_bytes" in samples[0]:
            entry["max_post_drop_leak_bytes"] = max(s["post_drop_leak_bytes"] for s in samples)
        if entry.get("max_post_drop_leak_bytes"):
            failures.append(
                f"{suite}/{workload}: post-drop leak {entry['max_post_drop_leak_bytes']} B"
            )

        # Copy stable metadata & compute medians for numeric latency/throughput fields.
        sample0 = samples[0]
        for key, value in sample0.items():
            if key in ("run", "_suite", "workload", "post_drop_leak_bytes"):
                continue
            if isinstance(value, bool):
                entry[key] = all(bool(s[key]) for s in samples)
            elif isinstance(value, (int, float)):
                vals = [s[key] for s in samples]
                if key.endswith("_ns") or key in (
                    "ops_per_sec",
                    "throughput_mb_per_sec",
                    "speedup",
                ):
                    med = median(vals)
                    entry[f"median_{key}"] = int(med) if key.endswith("_ns") else round(med, 2)
                else:
                    entry[key] = max(vals)

        # Suite-specific hard assertions.
        if workload.startswith("sink_fanout_"):
            if entry["batches_built"] != entry["updates"]:
                failures.append(
                    f"{workload}: batches_built={entry['batches_built']} != updates={entry['updates']}"
                )
            if not entry.get("shared_arc_ptr_verified", False):
                failures.append(f"{workload}: shared CanonicalPointEntry Arc verification failed")
        elif workload.startswith("slow_sink_isolation_"):
            if entry.get("healthy_blocked_events", 1) != 0:
                failures.append(
                    f"{workload}: healthy sinks blocked {entry['healthy_blocked_events']} times"
                )
            if entry["healthy_deliveries"] != entry["healthy_expected"]:
                failures.append(
                    f"{workload}: healthy_deliveries={entry['healthy_deliveries']} != {entry['healthy_expected']}"
                )
            if entry["degraded_retry_timers_max"] > entry["degraded_retry_timers_bound"]:
                failures.append(
                    f"{workload}: retry timers exceeded bound ({entry['degraded_retry_timers_max']} > {entry['degraded_retry_timers_bound']})"
                )
        elif workload == "group_fair_and_retry_index":
            if entry.get("small_devices_before_large_finishes") != 64:
                failures.append(f"{workload}: fair scheduling violated")
            if entry.get("retry_timers_active") != 512:
                failures.append(f"{workload}: retry timer index leaked duplicates")
        elif workload == "route_churn_and_fencing":
            if entry.get("torn_reads", 1) != 0:
                failures.append(f"{workload}: observed {entry['torn_reads']} torn reads")
            if entry["obsolete_acks_rejected"] != entry["churn_ops"]:
                failures.append(f"{workload}: missed obsolete ACK fencing")
        elif workload == "observation_multi_version_delta":
            if entry.get("delta_emitted_points") != 2 or not entry.get(
                "snapshot_fallback_triggered"
            ):
                failures.append(f"{workload}: multi-version delta or snapshot fallback failed")
        elif workload == "d2_borrowed_vs_owned_1000":
            if not entry.get("json_byte_identical"):
                failures.append(f"{workload}: borrowed view JSON diverged from owned")
            if entry.get("median_speedup", 0) < 1.2:
                failures.append(
                    f"{workload}: borrowed view speedup {entry.get('median_speedup')}x < 1.2x"
                )
        elif workload.startswith("compiled_mapped_json_"):
            if entry.get("compile_count") != 1:
                failures.append(f"{workload}: expected compile_count=1, got {entry.get('compile_count')}")
        elif workload.startswith("compiled_"):
            if entry.get("compile_count") != 0:
                failures.append(f"{workload}: expected compile_count=0, got {entry.get('compile_count')}")
        elif workload.startswith("ws_sparse_delta_") or workload.startswith("ws_full_snapshot_"):
            subs = entry["subscribers"]
            expected_per_tick = 0 if subs == 0 else 1
            if entry.get("serializations_per_tick") != expected_per_tick:
                failures.append(
                    f"{workload}: expected serializations_per_tick={expected_per_tick}, got {entry.get('serializations_per_tick')}"
                )
        elif workload == "ws_policy_churn_128":
            if entry.get("serializations_per_tick") != 2:
                failures.append(
                    f"{workload}: expected 2 serializations per policy generation, got {entry.get('serializations_per_tick')}"
                )

        summary.append(entry)

    rusage_summary = {}
    for pid, runs in process_metrics.items():
        rss_vals = [r["peak_rss_bytes"] for r in runs if r["peak_rss_bytes"] is not None]
        user_vals = [r["user_cpu_s"] for r in runs if r["user_cpu_s"] is not None]
        sys_vals = [r["sys_cpu_s"] for r in runs if r["sys_cpu_s"] is not None]
        real_vals = [r["real_s"] for r in runs if r["real_s"] is not None]
        rusage_summary[pid] = {
            "runs": len(runs),
            "median_real_s": round(median(real_vals), 3) if real_vals else None,
            "median_user_cpu_s": round(median(user_vals), 3) if user_vals else None,
            "median_sys_cpu_s": round(median(sys_vals), 3) if sys_vals else None,
            "median_peak_rss_bytes": int(median(rss_vals)) if rss_vals else None,
            "max_peak_rss_bytes": max(rss_vals) if rss_vals else None,
        }

    return summary, rusage_summary, failures


def git_head():
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()


def worker(directory):
    required = {PLAN, Path(__file__).resolve(), ROOT / "Cargo.lock"}
    for spec in PROFILERS:
        required.add(spec["source"])
    checkout = checkout_identity()
    workspace_inputs(directory / "source-tree", required)

    executables, events = build_release_profilers(directory)
    executable_digests = {pid: digest(path) for pid, path in executables.items()}
    raw_rows, process_metrics = run_profiler_trials(directory, executables)
    summary, rusage_summary, failures = aggregate_and_verify(raw_rows, process_metrics)

    require(checkout == checkout_identity() and executable_digests == {k: digest(v) for k, v in executables.items()},
            "P06 source or executables changed during verification")
    report = {
        "checkout": checkout,
        "phase": "P06",
        "scope": "phase_six_release_performance",
        "git_head": git_head(),
        "cargo_lock_sha256": digest(ROOT / "Cargo.lock"),
        "toolchain": toolchain(),
        "profile": "release",
        "profilers": {
            pid: {"executable": str(path), "sha256": executable_digests[pid]}
            for pid, path in executables.items()
        },
        "cargo_events_sha256": digest(events),
        "runs_per_coordinate": RUNS,
        "process_cpu_and_rss": rusage_summary,
        "local_p06_workloads_passed": not failures,
        "local_p06_failures": failures,
        "measurements": summary,
        "coverage": "incomplete" if failures else "complete",
        "remaining": failures,
    }
    write_report(directory, report)

    SUMMARY_DIR.mkdir(parents=True, exist_ok=True)
    current = SUMMARY_DIR / "current-summary.json"
    previous = SUMMARY_DIR / "previous-summary.json"
    if current.exists():
        previous.write_bytes(current.read_bytes())
    current.write_text(json.dumps(report, indent=2) + "\n")

    print(
        f"Phase-06 performance: {len(summary)} coordinates x {RUNS} runs; "
        f"failures={len(failures)}; summary={current}"
    )
    return int(bool(failures))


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
            "phase-six-performance",
            timeout=WORKER_TIMEOUT + 2400,
        )
        return status
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as cause:
        parser.exit(1, f"Phase-06 performance verification failed: {cause}\n")


if __name__ == "__main__":
    sys.exit(main())
