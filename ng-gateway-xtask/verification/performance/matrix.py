"""Validate the component profilers against their registered workloads before aggregation."""
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

from evidence import ROOT, evaluate, require, unique_object
from execution import run_recorded
from performance.observe_zero_rules import measured_environment
from command_receipt import compact_performance
from performance.observe_zero_rules import BASELINE_INTERMEDIATES


def build_profilers(directory, domain, packages):
    """Use the same locked workspace metadata and real measurement products as the Rust selector."""
    environment = measured_environment(os.environ)
    status, metadata = run_recorded(
        ["cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version", "1"],
        directory / "profiler-metadata", environment=environment)
    require(status == 0, "Could not load locked measurement metadata")
    command = ["cargo", "test", "--locked", "--offline", "--profile", "measurement", "-j", "2",
               *(part for package in packages for part in ("-p", package)), "--lib", "--no-run",
               "--message-format=json-render-diagnostics"]
    status, events = run_recorded(command, directory / "cargo-profilers", environment=environment, timeout=1800)
    require(status == 0, f"Could not compile {domain} profilers (exit {status})")
    selected = evaluate("profiler_units", domain=domain, metadata=str(metadata), events=str(events))
    return {name: Path(file) for name, file in selected.items()}, events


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


def measured_round(outcome):
    """Retain measured costs and source digests with the original terminal; discard raw sample ID streams."""
    def scalars(fields):
        return {key: value for key, value in fields.items()
                if value is None or type(value) in (bool, int, float) or isinstance(value, str) and len(value) <= 4096}

    def metrics(fields):
        return {**scalars(fields), **{key: metrics(value) for key, value in fields.items() if isinstance(value, dict) and key != "replacement_examples"}}

    summary = scalars(outcome)
    if "window_proof" in outcome:
        summary["window_proof"] = dict(outcome["window_proof"])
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
