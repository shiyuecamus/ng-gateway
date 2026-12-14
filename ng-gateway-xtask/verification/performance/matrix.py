"""Validate the component profilers against their registered workloads before aggregation."""
import json
import os
import re
import subprocess
import sys
from math import isfinite
from pathlib import Path
from tempfile import TemporaryDirectory

from evidence import ROOT, require, unique_object
from command_receipt import compact_performance
from performance.observe_zero_rules import BASELINE_INTERMEDIATES


def profile_trial(directory, executable, case, domain, suite, trial, prefix):
    """Measure one libtest process; CPU and peak RSS belong to this exact child."""
    timer = Path("/usr/bin/time")
    if sys.platform == "darwin":
        flags = ["-l"]
    elif sys.platform.startswith("linux"):
        flags = ["-f", "NG_PROFILE_USAGE %e %U %S %M"]
    else:
        raise ValueError("The performance host needs a supported process CPU/RSS sampler")
    name = f"{suite}-run-{trial}"
    stdout, stderr = (directory / (name + suffix) for suffix in (".stdout", ".stderr"))
    usage_file = directory / (name + ".usage")
    command = [timer, *flags, "-o", usage_file, executable, "--exact", case, "--ignored", "--nocapture", "--test-threads=1"]
    with stdout.open("xb") as out, stderr.open("xb") as err:
        result = subprocess.run(command, cwd=ROOT, env={**os.environ, f"NG_{domain.upper()}_PERF_RUN": str(trial), "LC_ALL": "C"},
                                stdout=out, stderr=err, timeout=300)
    require(result.returncode == 0, f"{domain}/{suite} trial {trial} exited {result.returncode}")
    usage = usage_file.read_text()
    if sys.platform == "darwin":
        clock = re.search(r"([0-9.]+)\s+real\s+([0-9.]+)\s+user\s+([0-9.]+)\s+sys", usage)
        memory = re.search(r"^\s*(\d+)\s+maximum resident set size\b", usage, re.MULTILINE)
        require(clock and memory, f"{name}: missing Darwin CPU/RSS observations")
        rss = int(memory[1])
    else:
        clock = re.search(r"^NG_PROFILE_USAGE ([0-9.]+) ([0-9.]+) ([0-9.]+) ([0-9]+)$", usage, re.MULTILINE)
        require(clock, f"{name}: missing Linux CPU/RSS observations")
        rss = int(clock[4]) * 1024
    require(rss > 0, f"{name}: invalid maximum resident set size")
    metrics = {"run": trial, "real_s": float(clock[1]), "user_cpu_s": float(clock[2]),
               "sys_cpu_s": float(clock[3]), "peak_rss_bytes": rss}
    rows = []
    for line in stdout.read_text().splitlines():
        line = line.removeprefix(f"test {case} ... ")
        if line.startswith(prefix):
            row = json.loads(line[len(prefix):], object_pairs_hook=unique_object)
            require(type(row.get("run")) is int and row["run"] == trial, f"{name}: invalid measured trial")
            rows.append(row)
    return rows, metrics


def summarize(domain, rows, processes):
    """Validate and aggregate complete measured windows in the Rust verifier."""
    binary = os.environ.get("NG_GATEWAY_VERIFIER")
    command = [binary] if binary else ["cargo", "xtask"]
    payload = json.dumps({"domain": domain, "rows": rows, "processes": processes}, allow_nan=False)
    child = subprocess.run([*command, "verify", "measurements"], input=payload, text=True, cwd=ROOT,
                           capture_output=True, check=False, timeout=240)
    require(child.returncode == 0, child.stderr[-2048:])
    return json.loads(child.stdout, object_pairs_hook=unique_object)


def validate_trials(rows, coordinates, coordinate, runs):
    """Require every registered coordinate exactly once in each trial with all actual metrics."""
    seen = set()
    for row in rows:
        key = coordinate(row)
        require(key in coordinates, f"Unregistered performance coordinate: {key}")
        trial = row.get("run")
        require(type(trial) is int and 1 <= trial <= runs, f"{key}: invalid trial {trial}")
        require((key, trial) not in seen, f"{key}: repeated trial {trial}")
        seen.add((key, trial))
        for field in coordinates[key].split():
            value = row.get(field)
            if field in {"shared_arc_ptr_verified", "json_byte_identical", "snapshot_fallback_triggered"}:
                valid = type(value) is bool
            elif field in {"ops_per_sec", "throughput_mb_per_sec", "speedup", "serializations_per_tick"}:
                valid = ((type(value) is int or (type(value) is float and isfinite(value))) and value >= 0)
            else:
                valid = type(value) is int and value >= 0
            require(valid, f"{key} trial {trial}: missing or invalid measurement {field}")
    missing = [(key, trial) for key in coordinates for trial in range(1, runs + 1)
               if (key, trial) not in seen]
    require(not missing, f"Missing performance coordinates or trials: {missing}")


STATE = "p50_ns p95_ns p99_ns max_ns ops_per_sec retained_bytes_peak post_drop_leak_bytes"
DIRTY = STATE + " iterations cow_copied_bytes_max words_scanned_per_drain"
STATE_COORDINATES = {
    **{("fixed_1_dirty_scale_devices", n, 64, 1, None): DIRTY + " retained_bytes_steady"
       for n in (100, 1000, 10000, 50000, 100000)},
    **{("fixed_1_dirty_scale_points", 1, n, 1, None): DIRTY + " retained_bytes_steady"
       for n in (64, 1024, 16384, 100000)},
    **{(name, 1, 1000, n, None): DIRTY for name, n in
       (("sparse_update", 1), ("full_page_update", 64), ("full_channel_update", 1000))},
    ("long_payload_and_old_reader", None, None, None, 32768): STATE + " iterations",
    ("config_churn_concurrent_readers", None, None, None, None):
        STATE + " reloads concurrent_reads torn_reads",
}


def state_coordinate(row):
    axes = tuple(row.get(field) for field in ("devices", "points_per_device", "dirty_points", "payload_bytes"))
    require(type(row.get("workload")) is str and all(value is None or type(value) is int for value in axes),
            "Invalid state workload coordinate types")
    return (row["workload"], *axes)


FANOUT = ("sinks updates batches_built total_deliveries shared_arc_ptr_verified route_lookup_p50_ns "
          "route_lookup_p99_ns batch_build_p50_ns batch_build_p99_ns fanout_p50_ns fanout_p95_ns "
          "fanout_p99_ns ops_per_sec peak_retained_bytes post_drop_leak_bytes")
SLOW = ("sinks healthy_sinks healthy_deliveries healthy_expected healthy_blocked_events healthy_p50_ns "
        "healthy_p99_ns ops_per_sec degraded_retry_timers_max degraded_retry_timers_bound")
ENCODE = ("samples compile_count template_p99_ns encode_p50_ns encode_p95_ns encode_p99_ns ops_per_sec "
          "output_bytes throughput_mb_per_sec peak_retained_bytes post_drop_leak_bytes")
WS = ("subscribers serializations_total serializations_per_tick tick_p50_ns tick_p95_ns tick_p99_ns "
      "ops_per_sec post_drop_leak_bytes")
DELIVERY_COORDINATES = {
    **{("northward", f"sink_fanout_{n}"): FANOUT for n in (1, 4, 16)},
    **{("northward", f"slow_sink_isolation_{n}"): SLOW for n in (4, 16)},
    ("northward", "group_fair_and_retry_index"):
        "small_devices_before_large_finishes retry_timers_active retry_due_probe_p50_ns retry_due_probe_p99_ns ops_per_sec",
    ("northward", "route_churn_and_fencing"):
        "churn_ops concurrent_reads torn_reads obsolete_acks_rejected ops_per_sec post_drop_leak_bytes",
    ("northward", "observation_multi_version_delta"):
        "unchanged_p50_ns unchanged_p99_ns delta_2pt_p50_ns delta_2pt_p99_ns delta_emitted_points "
        "snapshot_fallback_triggered post_drop_leak_bytes",
    ("codec", "d2_borrowed_vs_owned_1000"):
        "samples wire_bytes owned_p50_ns owned_p99_ns borrowed_p50_ns borrowed_p99_ns speedup json_byte_identical "
        "iterations owned_allocations owned_allocated_bytes borrowed_allocations borrowed_allocated_bytes",
    **{("codec", f"compiled_{name}"): ENCODE for name in
       ("envelope_json_64", "kv_64", "timeseries_rows_64", "mapped_json_64", "mapped_json_256")},
    **{("ws", f"ws_{shape}_{n}"): WS + " points ticks cache_hits_total body_bytes peak_retained_bytes"
       for shape in ("sparse_delta", "full_snapshot") for n in (0, 1, 32, 128)},
    ("ws", "ws_policy_churn_128"): WS + " distinct_projections policy_rotations",
}


def measured_round(outcome):
    """Retain measured costs and source digests with the original terminal; discard raw sample ID streams."""
    def scalars(fields):
        return {key: value for key, value in fields.items()
                if value is None or type(value) in (bool, int, float) or isinstance(value, str) and len(value) <= 4096}

    def metrics(fields):
        return {**scalars(fields), **{key: metrics(value) for key, value in fields.items() if isinstance(value, dict) and key != "replacement_examples"}}

    summary = scalars(outcome)
    if "superseded_ids" in outcome:
        summary["replacement_count"] = len(outcome["superseded_ids"])
    if "thermal_observations" in outcome:
        summary["thermal_observations"] = outcome["thermal_observations"]
    for field in ("ingress", "resources", "process", "process_resources", "resident", "phases", "failures", "throughput", "entry", "visitor",
                  "retained_reader", "activations", "compile_latency_ns", "encode_latency_ns", "physical_coverage",
                  "byte_costs", "observations_sha256", "delivery_coverage", "input_fences"):
        if isinstance(outcome.get(field), dict):
            summary[field] = metrics(outcome[field])
    for field in ("clients", "readers", "destinations"):
        if isinstance(outcome.get(field), list):
            require(len(outcome[field]) <= 128, "Unexpected performance reader or destination count")
            summary[field] = [metrics(row) for row in outcome[field]]
    return summary


def measure_host(directory, scope, collect):
    """Retire an isolated comparator and its raw captures after independent replay."""
    token = BASELINE_INTERMEDIATES.set(directory / "baseline-build-cache")
    try:
        with TemporaryDirectory(prefix=scope + "-", dir=directory) as temporary:
            observation, remaining = collect(Path(temporary))
            if isinstance(remaining, dict):
                remaining = [error for errors in remaining.values() for error in errors]
            return compact_performance(observation, round_projection=measured_round), remaining
    finally:
        BASELINE_INTERMEDIATES.reset(token)
