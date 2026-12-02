#!/usr/bin/env python3.13
"""Measure the registered monitor subscriber scales in both original Release hosts."""

import argparse
from datetime import datetime, timedelta
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_receipt import PROTOCOL_TESTS, input_paths, source_identity, toolchain, workspace_inputs
from check import ROOT, digest, require
from execution import execute, save
from performance.delivery import METER, REGISTER, physical_stimuli
from performance.ingress import ingress_samples
from performance.monitor import monitor_window
from performance.observe_mapped_json import compare, execution_order, recipe_for
from performance.observe_zero_rules import (
    BENCHMARK, MODBUS_IMAGE, REGISTRY, artifact, build, release_profile, verify_build, workbook,
)
from performance.paired_receipt import OBSERVATION_FEATURE, inside, read_receipt, verified_reference
from performance.stage_observer import baseline_sources, stage_baseline

SCOPE = "websocket"
WORK_DIRECTORY = "websocket"
RECEIPT = "websocket-receipt.json"
ROUND_TIMEOUT_SECONDS = 210
TRANSPORT_OBSERVER = "ng-gateway-web/src/observation.rs"


def observer_inputs(registry):
    """Bind the normal HTTP/WS actor, its original peer and the approved source placement."""
    return input_paths() | {
        REGISTRY, Path(__file__).resolve(), BENCHMARK,
        *(BENCHMARK.with_name(name) for name in ("monitor-actor.mjs", "monitor.py", "delivery.py",
                                                "stage_observer.py", "observe_zero_rules.py",
                                                "observe_mapped_json.py", "ingress.py")),
        PROTOCOL_TESTS / "fixtures/peers/modbus_tcp.c",
        ROOT / registry["baseline_reference"]["observer_sources"][SCOPE],
    }


def plan_for(role, inputs, products, subscribers, recipe):
    return {
        "role": role, "points": 1, "period_ms": recipe["period_ms"], "source_sha256": inputs["source_sha256"],
        "runtime_storage_bytes": 512 * 1024 * 1024, "align_peer_start": True,
        **products, "peer": inputs["peer"], "validator": inputs["validator"], "channels": [inputs["channel"]],
        "monitor": {"subscribers": subscribers, **recipe["observation"]},
    }


def run_round(directory, role, inputs, products, subscribers, recipe):
    """Run the actual authorized transport actor and match its original outcomes."""
    directory.mkdir()
    plan, output = directory / "schedule.json", directory / "output"
    save(plan, plan_for(role, inputs, products, subscribers, recipe))
    terminal = execute(["node", str(BENCHMARK), str(plan), str(output)], directory, ROOT / "target",
                       ROUND_TIMEOUT_SECONDS, separate_stderr=True, environment={**os.environ, "TMPDIR": str(directory)})
    save(directory / "terminal.json", terminal)
    if terminal["state"] != "PASSED":
        lines = Path(terminal["stderr"]["path"]).read_text(errors="replace").splitlines()
        return {"state": terminal["state"], "exit_code": terminal["exit_code"], "detail": "\n".join(lines[-10:])}
    return read_round(directory, role, inputs, products, subscribers, recipe)


def read_round(directory, role, inputs, products, subscribers, recipe):
    """Read the original monitor trace, client receive sequence, physical peer and process."""
    plan, output = directory / "schedule.json", directory / "output"
    terminal = read_receipt(directory / "terminal.json")
    require(terminal["state"] == "PASSED" and type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and terminal["argv"] == ["node", str(BENCHMARK), str(plan), str(output)]
            and terminal["cwd"] == str(ROOT) and terminal["target"] == str(ROOT / "target")
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit")),
            "Monitor proof needs the actual successful Gateway fixture terminal")
    for stream in ("log", "stderr"):
        verified_reference(terminal[stream])
    data = read_receipt(plan)
    require(data == plan_for(role, inputs, products, subscribers, recipe),
            "Scheduled monitor inputs differ from the original profile or subscriber count")
    report = read_receipt(output / "report.json")
    trace, ingress = output / "monitor-transport.tsv", output / "ingress.tsv"
    require(report["state"] == "PASSED" and report["scope"] == "websocket_observation"
            and report["source_sha256"] == inputs["source_sha256"] and report["role"] == role and report["points"] == 1
            and report["configuration_sha256"] == digest(output / "gateway.toml")
            and report["monitor_sha256"] == digest(trace) and report["ingress_sha256"] == digest(ingress)
            and report["artifacts"] == [data[key] for key in ("host", "image", "peer", "validator")] + data["channels"],
            "The actual Gateway did not use the selected Cargo artifacts and Modbus input")
    channel, = report["channels"]
    row, = read_receipt(output / "sqlite-readback.json")
    require(row == {"channel_id": channel["id"], "points": 1, "devices": 1}, "Wrong durable monitor device")
    retirement = read_receipt(output / "process-retirement.json")
    physical, = retirement["peers"]
    require(retirement["gateway"] == {"code": 0, "signal": None} and physical["drain"] is True
            and physical["signal"] == "SIGTERM", "Actual Gateway or Modbus peer did not retire normally")
    readers = read_receipt(output / "monitor-clients.json")
    require(len(readers) == subscribers, "The workload omitted an approved authorized monitor")
    ingress_result = ingress_samples(ingress, recipe["observation"])
    require(ingress_result["failed"] == 0 and ingress_result["accepted"] > 0
            and ingress_result.get("committed_batch_ids"), "The monitor workload missed original successful publications")
    stimuli = physical_stimuli(output / "channel-1-peer.jsonl")
    facts = monitor_window(trace, readers, stimuli, ingress_result, recipe["observation"])
    resources = read_receipt(output / "process-resources.json")
    start, end = (resources[key] for key in ("start", "end"))
    require(int(end["monotonic_ns"]) > int(start["monotonic_ns"]) and 0 <= start["cpu_time_ns"] <= end["cpu_time_ns"]
            and all(type(row[field]) is int and row[field] > 0 for row in (start, end)
                    for field in ("rss_bytes", "open_file_descriptors", "threads")),
            "The actual monitor process resource samples are incomplete")
    residency = read_receipt(output / "resident-owners.json")
    require(all(int(snapshot["native"]["images"]["used"]) == 1 and int(snapshot["native"]["bytes"]["used"]) > 0
                and int(snapshot["retained"]["retained"]["used"]) >= 0 for snapshot in residency.values()),
            "The measured monitor workload lost its real native driver or retained-state owner")
    return {"state": "PASSED", "exit_code": 0, "resources": resources, "residency": residency,
            "ingress": ingress_result, **facts}


def check_build_profiles(baseline, candidate, registry):
    require(baseline == candidate and baseline["host"]["features"] == ["phase01-observation"]
            and not baseline["image"]["features"]
            and all(row["profile"]["opt_level"] == registry["host_profile"]["opt_level"]
                    for row in baseline.values()),
            "Monitor build roles did not use equivalent Release profiles and observation features")


def summarize(index, rows, registry):
    return {
        "phase": "P01", "scope": SCOPE, "profile": registry["host_profile"], "scales": rows,
        "source_sha256": index["source_sha256"]["candidate"], "baseline_commit": index["baseline_commit"],
        "baseline_source_sha256": index["source_sha256"]["baseline"],
        "baseline_overlay_sha256": index["baseline_overlay_sha256"], "compiler": index["compiler"],
        "machine": index["machine"], "cargo_events_sha256": index["cargo_events_sha256"],
        "products": {role: {name: artifact["sha256"] for name, artifact in references.items()}
                     for role, references in index["products"].items()},
        "complete": ([row["subscribers"] for row in rows] == registry["workloads"][SCOPE]["subscribers"]
                     and all(row["complete"] and len(row["pairs"]) == index["pairs"]
                             and all(result["state"] == "PASSED" for pair in row["pairs"]
                                     for result in pair["results"].values()) for row in rows)),
    }

def verify_monitor(path, registry, sources):
    """Recompute the current four monitor scales from their original receipts."""
    index = read_receipt(path)
    work = inside(path.parent / WORK_DIRECTORY)
    comparison = registry["comparison"]
    scales = registry["workloads"][SCOPE]["subscribers"]
    require(index["schema_version"] == 1 and index["scales"] == scales
            and type(index["pairs"]) is int and index["pairs"] >= comparison["minimum_pairs"]
            and index["machine"] == platform.machine() and index["compiler"] == toolchain(),
            "Monitor measurements lack the registered scales, pairs, machine or compiler")
    observed = index["inputs_sha256"]
    require(set(observed) <= sources.keys() and all(sources[path] == sha for path, sha in observed.items())
            and {path.relative_to(ROOT).as_posix() for path in observer_inputs(registry)} <= observed.keys()
            and source_identity(observed) == index["source_sha256"]["candidate"], "Monitor source inputs changed")
    commit, original, _, overlay = baseline_sources(registry, SCOPE)
    staged = {**original, **overlay}
    require(index["baseline_commit"] == commit and source_identity(original) == index["source_sha256"]["baseline"]
            and source_identity(staged) == index["baseline_overlay_sha256"]
            and staged[TRANSPORT_OBSERVER] == observed[TRANSPORT_OBSERVER]
            and all(digest(work / "baseline" / path) == value for path, value in staged.items()),
            "The monitor used a different approved Git source or observation placement")
    inputs = index["inputs"]
    require(set(inputs) == {"peer", "validator", "workbook"}, "Unexpected monitor input roles")
    for reference in inputs.values():
        verified_reference(reference)
    require(verified_reference(inputs["workbook"]) == work / "channel-1.xlsx", "Unexpected monitor request workbook")
    products = index["products"]
    require(set(products) == {"baseline", "candidate"}, "Monitor actual build roles changed")
    configurations = {}
    for role, references in products.items():
        checkout, target = (ROOT, ROOT / "target") if role == "candidate" else (work / "baseline", work / "baseline-target")
        configurations[role] = verify_build(work / f"{role}-build", checkout, target, (OBSERVATION_FEATURE,),
                                            {"image": MODBUS_IMAGE}, references)
    check_build_profiles(configurations["baseline"], configurations["candidate"], registry)
    require(index["cargo_events_sha256"] == {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
            "Monitor's actual Cargo events changed")
    channel = {"channel": 1, "point_rows": 1, **inputs["workbook"]}
    recipe = recipe_for(registry)
    rows, previous_end = [], None
    for subscribers in scales:
        pairs = []
        for number in range(1, index["pairs"] + 1):
            order, results = execution_order(number), {}
            for role in order:
                directory = inside(work / f"{subscribers}-{number}-{role}")
                terminal = read_receipt(directory / "terminal.json")
                started, elapsed = datetime.fromisoformat(terminal["at_utc"]), terminal["elapsed_seconds"]
                require(type(elapsed) in (int, float) and elapsed > 0
                        and (previous_end is None or started >= previous_end),
                        "Monitor runs were not executed in the registered non-overlapping order")
                previous_end = started + timedelta(seconds=elapsed)
                selected = {"peer": inputs["peer"], "validator": inputs["validator"], "channel": channel,
                            "source_sha256": index["source_sha256"][role]}
                results[role] = read_round(directory, role, selected, products[role], subscribers, recipe)
            pairs.append({"pair": number, "order": order, "results": results})
        rows.append({"subscribers": subscribers, **compare(pairs, comparison)})
    return summarize(index, rows, registry)


def paired_monitor(work, registry, peer, validator, *, selected=None, pairs=None):
    """Build both exact Release hosts once, then alternate every registered scoped input."""
    require(all(reference.is_file() and os.access(reference, os.X_OK) for reference in (peer, validator)),
            "The monitor workload needs the registered Modbus peer and XSD validator")
    scales = registry["workloads"][SCOPE]["subscribers"]
    selected = scales if selected is None else selected
    comparison = registry["comparison"]
    count = comparison["minimum_pairs"] if pairs is None else pairs
    require(selected and len(selected) == len(set(selected)) and set(selected) <= set(scales) and count > 0,
            "Monitor coordinates differ from the approved workload")
    work.mkdir()
    required = observer_inputs(registry)
    sources = workspace_inputs(work / "source-before", required)
    checkout = work / "baseline"
    base, frozen, staged, _, _ = stage_baseline(checkout, registry, SCOPE)
    release = release_profile(ROOT)
    require(registry["host_profile"]["cargo_profile"] == "release" and release_profile(checkout) == release
            and all(release.get(name.replace("_", "-")) == value for name, value in registry["host_profile"].items()
                    if name != "cargo_profile")
            and digest(checkout / "rust-toolchain.toml") == sources["rust-toolchain.toml"]
            and staged[TRANSPORT_OBSERVER] == sources[TRANSPORT_OBSERVER],
            "Monitor builds did not use the approved same compiler and Release profile")
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True,
                                       timeout=15).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    roles = {
        "baseline": build(work / "baseline-build", checkout,
                          {**environment, "CARGO_TARGET_DIR": str(work / "baseline-target")}),
        "candidate": build(work / "candidate-build", ROOT, environment),
    }
    check_build_profiles(roles["baseline"][1], roles["candidate"][1], registry)
    origin = {"baseline": source_identity(frozen), "candidate": source_identity(sources)}
    table = work / "channel-1.xlsx"
    workbook(table, 1, 1, names=(METER, REGISTER))
    inputs = {"peer": artifact(peer), "validator": artifact(validator), "workbook": artifact(table)}
    channel = {"channel": 1, "point_rows": 1, **inputs["workbook"]}
    recipe = recipe_for(registry)
    rows = []
    for subscribers in selected:
        pairs = []
        for number in range(1, count + 1):
            order, results = execution_order(number), {}
            for role in order:
                current = {"peer": inputs["peer"], "validator": inputs["validator"],
                           "channel": channel, "source_sha256": origin[role]}
                try:
                    results[role] = run_round(work / f"{subscribers}-{number}-{role}", role, current,
                                              roles[role][0], subscribers, recipe)
                except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                    results[role] = {"state": "FAILED", "detail": str(error).replace(str(work) + "/", "")}
                outcome = results[role]
                print(f"websocket {subscribers} subscribers pair {number} {role} {outcome['state']} "
                      f"{outcome.get('detail', '')}", file=sys.stderr, flush=True)
            pairs.append({"pair": number, "order": order, "results": results})
            if any(result["state"] != "PASSED" for result in results.values()):
                break
        rows.append({"subscribers": subscribers, **compare(pairs, comparison)})
        if len(pairs) != count or any(result["state"] != "PASSED" for result in pairs[-1]["results"].values()):
            break
    require(sources == workspace_inputs(work / "source-after", required),
            "The primary workspace changed during the original monitor measurement")
    index = {
        "schema_version": 1, "scales": selected, "pairs": count, "source_sha256": origin, "inputs_sha256": sources,
        **base, "baseline_overlay_sha256": source_identity(staged), "inputs": inputs, "compiler": toolchain(),
        "machine": platform.machine(), "products": {role: data[0] for role, data in roles.items()},
        "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in roles},
    }
    save(work.parent / RECEIPT, index)
    return summarize(index, rows, registry)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--modbus-peer", type=Path, required=True)
    parser.add_argument("--validator", type=Path, required=True)
    parser.add_argument("--subscribers", type=int, action="append")
    parser.add_argument("--pairs", type=int, help="rehearse fewer rounds without qualifying the workload")
    args = parser.parse_args()
    try:
        registry = read_receipt(REGISTRY)
        with TemporaryDirectory(prefix="p01-websocket-", dir=ROOT / "target") as directory:
            folder = Path(directory)
            result = paired_monitor(folder / WORK_DIRECTORY, registry, args.modbus_peer.resolve(strict=True),
                                    args.validator.resolve(strict=True), selected=args.subscribers, pairs=args.pairs)
            if result["complete"]:
                current = workspace_inputs(folder / "current-source", observer_inputs(registry))
                require(result == verify_monitor(folder / RECEIPT, registry, current),
                        "The independent monitor replay disagrees with the measured batch")
            print(json.dumps(result, sort_keys=True))
            return 0 if result["complete"] else 1
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Monitor observation failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
