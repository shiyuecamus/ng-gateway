#!/usr/bin/env python3.13
"""Observe the real two-device publication and retained read owner in both Release hosts."""

from datetime import datetime, timedelta
import os
from pathlib import Path
import platform
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_receipt import source_identity, toolchain, workspace_inputs
from check import ROOT, digest, require
from execution import execute, save
from performance.delivery import REGISTER, physical_stimuli
from performance.ingress import ingress_samples
from performance.observe_monitor import (
    check_build_profiles, compare, execution_order, observer_inputs as monitor_inputs, recipe_for,
)
from performance.observe_zero_rules import (
    BENCHMARK, MODBUS_IMAGE, REGISTRY, artifact, build, release_profile, verify_build, write_workbook,
)
from performance.paired_receipt import OBSERVATION_FEATURE, inside, read_receipt, verified_reference
from performance.snapshot import DEVICES, POINTS, verify_snapshots
from performance.stage_observer import baseline_sources, stage_baseline

SCOPE = "snapshot"
WORK_DIRECTORY = "snapshot"
RECEIPT = "snapshot-receipt.json"
ROUND_TIMEOUT_SECONDS = 200
OBSERVERS = ("ng-gateway-core/src/southward/snapshot_observation.rs", "ng-gateway-web/src/snapshot_observation.rs")


def observer_inputs(registry):
    return monitor_inputs(registry) | {
        Path(__file__).resolve(), BENCHMARK.with_name("snapshot.py"),
        ROOT / registry["baseline_reference"]["observer_sources"][SCOPE],
    }


def snapshot_workbook(path):
    """Admit two independent device names on the same physical slave and disjoint ranges."""
    points = (
        (DEVICES[address // 50], "libmodbus", 1, f"Register {address}",
         REGISTER if address in (0, 50) else f"register-{address}", "Telemetry",
         "UInt16", "Read", "Read Holding Registers", address, 1)
        for address in range(POINTS)
    )
    write_workbook(path, points)


def schedule(role, source, products, inputs, recipe):
    return {
        "role": role, "source_sha256": source, "points": POINTS, "period_ms": recipe["period_ms"],
        "runtime_storage_bytes": 512 * 1024 * 1024, "align_peer_start": True, **products,
        "peer": inputs["peer"], "validator": inputs["validator"],
        "channels": [{"channel": 1, "point_rows": POINTS, **inputs["workbook"]}],
        "snapshot": recipe["observation"],
    }


def run_round(directory, plan):
    directory.mkdir()
    path, output = directory / "schedule.json", directory / "output"
    save(path, plan)
    terminal = execute(["node", str(BENCHMARK), str(path), str(output)], directory, ROOT / "target",
                       ROUND_TIMEOUT_SECONDS, separate_stderr=True, environment={**os.environ, "TMPDIR": str(directory)})
    save(directory / "terminal.json", terminal)
    if terminal["state"] != "PASSED":
        lines = Path(terminal["stderr"]["path"]).read_text(errors="replace").splitlines()
        return {"state": terminal["state"], "exit_code": terminal["exit_code"], "detail": "\n".join(lines[-10:])}
    return read_round(directory, plan)


def read_round(directory, plan):
    """Read only the exact scheduled live Gateway and actual independent reader outputs."""
    path, output = directory / "schedule.json", directory / "output"
    terminal = read_receipt(directory / "terminal.json")
    require(terminal["state"] == "PASSED" and terminal["exit_code"] == 0
            and terminal["cwd"] == str(ROOT) and terminal["target"] == str(ROOT / "target")
            and terminal["argv"] == ["node", str(BENCHMARK), str(path), str(output)]
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit"))
            and read_receipt(path) == plan, "The actual snapshot workload did not run to its expected terminal")
    for key in ("log", "stderr"):
        verified_reference(terminal[key])
    report = read_receipt(output / "report.json")
    require(report["state"] == "PASSED" and report["scope"] == "snapshot_observation"
            and report["source_sha256"] == plan["source_sha256"] and report["role"] == plan["role"]
            and report["points"] == POINTS
            and report["artifacts"] == [plan[key] for key in ("host", "image", "peer", "validator")] + plan["channels"],
            "Snapshot actor did not observe the selected source, products or actual physical topology")
    for key, name in (("configuration_sha256", "gateway.toml"), ("ingress_sha256", "ingress.tsv"),
                      ("monitor_sha256", "monitor-transport.tsv"), ("publications_sha256", "snapshot-publications.tsv"),
                      ("readers_sha256", "snapshot-readers.tsv")):
        require(digest(output / name) == report[key], f"Actual snapshot output changed: {name}")
    channel, = report["channels"]
    roster = {row["name"]: row["id"] for row in channel["roster"]}
    require(set(roster) == set(DEVICES) and set(roster.values()) == set(channel["actual_devices"]),
            "Actual persisted device roster differs from the two selected readers")
    row, = read_receipt(output / "sqlite-readback.json")
    require(row == {"channel_id": channel["id"], "points": POINTS, "devices": len(DEVICES)},
            "Original SQLite did not retain the complete two-device workload")
    retirement = read_receipt(output / "process-retirement.json")
    peer, = retirement["peers"]
    require(retirement["gateway"] == {"code": 0, "signal": None} and peer["signal"] == "SIGTERM"
            and peer["drain"] is True, "The original snapshot Gateway and physical peer did not retire")
    observation = plan["snapshot"]
    ingress = ingress_samples(output / "ingress.tsv", observation)
    physical = physical_stimuli(output / "channel-1-peer.jsonl", registers=POINTS)
    readers = read_receipt(output / "monitor-clients.json")
    result = verify_snapshots(output, readers, tuple(roster[name] for name in DEVICES), physical,
                              observation, ingress, plan["role"])
    resources = read_receipt(output / "process-resources.json")
    start, end = (resources[key] for key in ("start", "end"))
    require(int(end["monotonic_ns"]) > int(start["monotonic_ns"]) and 0 <= start["cpu_time_ns"] <= end["cpu_time_ns"]
            and all(type(row[key]) is int and row[key] > 0 for row in (start, end)
                    for key in ("rss_bytes", "open_file_descriptors", "threads")),
            "The actual snapshot process omitted resource observations")
    resident = read_receipt(output / "resident-owners.json")
    require(all(int(value["native"]["images"]["used"]) == 1 and int(value["native"]["bytes"]["used"]) > 0
                and int(value["retained"]["retained"]["used"]) >= 0 for value in resident.values()),
            "The measured snapshot lost its actual native image or retained-state owner")
    return {"state": "PASSED", "exit_code": 0, **result, "resources": resources,
            "ingress": ingress, "resident": resident}


def summary(index, pairs, registry):
    counts = compare(pairs, registry["comparison"])
    return {"phase": "P01", "scope": SCOPE, "source_sha256": index["source_sha256"]["candidate"],
            "baseline_commit": index["baseline_commit"], "baseline_source_sha256": index["source_sha256"]["baseline"],
            "baseline_overlay_sha256": index["baseline_overlay_sha256"], "profile": registry["host_profile"],
            "cargo_events_sha256": index["cargo_events_sha256"],
            "products": {role: {key: value["sha256"] for key, value in data.items()}
                         for role, data in index["products"].items()},
            **counts,
            "complete": counts["complete"] and len(pairs) == index["pairs"]
            and all(result["state"] == "PASSED" for pair in pairs for result in pair["results"].values())}


def verify_snapshot(receipt, registry, sources):
    """Recompute each independently observed pair on the exact current build and fixed reference."""
    work = inside(receipt.parent / WORK_DIRECTORY)
    index = read_receipt(receipt)
    require(index["schema_version"] == 1 and type(index["pairs"]) is int
            and index["pairs"] >= registry["comparison"]["minimum_pairs"]
            and index["compiler"] == toolchain() and index["machine"] == platform.machine(),
            "Snapshot receipt lacks the registered number of actual Release pairs or build context")
    snapshot = index["inputs_sha256"]
    require(set(snapshot) <= sources.keys() and all(sources[key] == sha for key, sha in snapshot.items())
            and {path.relative_to(ROOT).as_posix() for path in observer_inputs(registry)} <= snapshot.keys()
            and source_identity(snapshot) == index["source_sha256"]["candidate"],
            "Snapshot receipt differs from the main-workspace inputs")
    commit, frozen, _, overlay = baseline_sources(registry, SCOPE)
    staged = {**frozen, **overlay}
    require(index["baseline_commit"] == commit and source_identity(frozen) == index["source_sha256"]["baseline"]
            and source_identity(staged) == index["baseline_overlay_sha256"]
            and all(staged[name] == snapshot[name] for name in OBSERVERS)
            and all(digest(work / "baseline" / name) == sha for name, sha in staged.items()),
            "Snapshot baseline differs from the original Git source and exact observation placement")
    inputs = index["inputs"]
    require(set(inputs) == {"peer", "validator", "workbook"}, "Snapshot receipt has unexpected physical inputs")
    for value in inputs.values():
        verified_reference(value)
    require(verified_reference(inputs["workbook"]) == work / "channel-1.xlsx", "Snapshot workbook changed")
    products = index["products"]
    require(set(products) == {"baseline", "candidate"}, "Snapshot actual executable roles changed")
    configurations = {}
    for role, selected in products.items():
        checkout, target = (ROOT, ROOT / "target") if role == "candidate" else (work / "baseline", work / "baseline-target")
        directory = work / f"{role}-build"
        configurations[role] = verify_build(directory, checkout, target, (OBSERVATION_FEATURE,),
                                            {"image": MODBUS_IMAGE}, selected)
    check_build_profiles(configurations["baseline"], configurations["candidate"], registry)
    require(index["cargo_events_sha256"] == {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
            "The actual snapshot Cargo events changed")
    recipe = recipe_for(registry)
    pairs, previous_end = [], None
    for number in range(1, index["pairs"] + 1):
        order, results = execution_order(number), {}
        for role in order:
            directory = inside(work / f"{number}-{role}")
            terminal = read_receipt(directory / "terminal.json")
            start = datetime.fromisoformat(terminal["at_utc"])
            require(terminal["elapsed_seconds"] > 0 and (previous_end is None or start >= previous_end),
                    "Snapshot runs overlapped or changed their registered order")
            previous_end = start + timedelta(seconds=terminal["elapsed_seconds"])
            plan = schedule(role, index["source_sha256"][role], products[role], inputs, recipe)
            results[role] = read_round(directory, plan)
        pairs.append({"pair": number, "order": order, "results": results})
    return summary(index, pairs, registry)


def paired_snapshot(work, registry, peer, validator, *, pairs=None):
    """Build both original roles and run the same live two-device snapshot trajectory."""
    require(all(value.is_file() and os.access(value, os.X_OK) for value in (peer, validator)),
            "The snapshot workload requires the independent Modbus peer and XML validator")
    count = registry["comparison"]["minimum_pairs"] if pairs is None else pairs
    require(count > 0, "Snapshot needs a real scheduled pair")
    work.mkdir()
    required = observer_inputs(registry)
    sources = workspace_inputs(work / "source-before", required)
    original = work / "baseline"
    reference, frozen, staged, _, _ = stage_baseline(original, registry, SCOPE)
    profile = release_profile(ROOT)
    require(registry["host_profile"]["cargo_profile"] == "release" and release_profile(original) == profile
            and all(profile.get(key.replace("_", "-")) == value for key, value in registry["host_profile"].items()
                    if key != "cargo_profile")
            and digest(original / "rust-toolchain.toml") == sources["rust-toolchain.toml"]
            and all(staged[name] == sources[name] for name in OBSERVERS),
            "Snapshot roles must share the approved compiler, profile and workload observers")
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True,
                                       timeout=15).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    baseline, base_profile = build(work / "baseline-build", original,
                                  {**environment, "CARGO_TARGET_DIR": str(work / "baseline-target")})
    current, current_profile = build(work / "candidate-build", ROOT, environment)
    check_build_profiles(base_profile, current_profile, registry)
    products = {"baseline": baseline, "candidate": current}
    origins = {"baseline": source_identity(frozen), "candidate": source_identity(sources)}
    workbook = work / "channel-1.xlsx"
    snapshot_workbook(workbook)
    inputs = {"peer": artifact(peer), "validator": artifact(validator), "workbook": artifact(workbook)}
    recipe = recipe_for(registry)
    rows = []
    for number in range(1, count + 1):
        order, results = execution_order(number), {}
        for role in order:
            directory = work / f"{number}-{role}"
            plan = schedule(role, origins[role], products[role], inputs, recipe)
            try:
                results[role] = run_round(directory, plan)
            except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as failure:
                results[role] = {"state": "FAILED", "detail": str(failure).replace(str(work) + "/", "")}
            actual = results[role]
            print(f"snapshot pair {number} {role} {actual['state']} {actual.get('detail', '')}",
                  file=sys.stderr, flush=True)
        rows.append({"pair": number, "order": order, "results": results})
        if any(result["state"] != "PASSED" for result in results.values()):
            break
    require(workspace_inputs(work / "source-after", required) == sources,
            "The main-workspace inputs changed during snapshot measurement")
    index = {"schema_version": 1, "pairs": count, **reference, "source_sha256": origins,
             "inputs_sha256": sources, "baseline_overlay_sha256": source_identity(staged),
             "inputs": inputs, "machine": platform.machine(), "compiler": toolchain(), "products": products,
             "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products}}
    save(work.parent / RECEIPT, index)
    return summary(index, rows, registry)
