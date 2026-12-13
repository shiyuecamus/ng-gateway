"""Resume lifecycle by measuring a new complete 1,000/100 cohort."""

import json
import os
from pathlib import Path
import subprocess

from build_receipt import build_events, source_identity, toolchain, workspace_inputs
from performance.paired_receipt import REFERENCE
from check import ROOT, digest, require, source_bindings_identity
from command_receipt import compact_performance
from execution import ordered_measurement_end, save
from performance import collection_prepare, observe_dirty as dirty
from performance.observe_delivery import RECEIPT as DELIVERY_RECEIPT, SCOPES as DELIVERY_SCOPES, verify_delivery
from performance.observe_mapped_json import RECEIPT as MAPPING_RECEIPT, SCOPE as MAPPING_SCOPE, verify_mapping
from performance.observe_monitor import RECEIPT as MONITOR_RECEIPT, SCOPE as MONITOR_SCOPE, verify_monitor
from performance.observe_native_abi import RECEIPT as ABI_RECEIPT, SCOPE as ABI_SCOPE, verify_native_abi
from performance.observe_snapshot import RECEIPT as SNAPSHOT_RECEIPT, SCOPE as SNAPSHOT_SCOPE, verify_snapshot
from performance.observe_zero_rules import (
    PEER_ENV, RECEIPT as ZERO_RECEIPT, SCOPE as ZERO_SCOPE, VALIDATOR_ENV, verify_zero_rules,
)
from performance.paired_receipt import inside, read_receipt, verified_reference
from checkout import entry, git, identity, names
from rust_cases import write_report

COORDINATE = {"scope": "fixed_dirty", "points": 1000, "changed": 100}
SHAPE_FIELDS = tuple(COORDINATE)
VERIFIER = ROOT / "ng-gateway-xtask/verification/performance/verify.py"
ORCHESTRATION_FILES = {
    "ng-gateway-xtask/verification/README.md",
    "ng-gateway-xtask/tests/resume_comparison.py",
    "ng-gateway-xtask/verification/performance/verify.py",
}
COLLECTOR_FAILURE = "The measured collectors failed, timed out, stalled, or reset:"
LIFECYCLE_COMMAND = ["cargo", "xtask", "verify", "performance", "--suite", "gateway", "--comparison", "lifecycle"]


def reference(path):
    path = inside(path)
    return {"path": str(path), "sha256": digest(path)}


def current_ui():
    checkout = ROOT / "ng-gateway-ui"
    return {
        "head": git(checkout, "rev-parse", "HEAD").decode().strip(),
        "lock_sha256": digest(checkout / "pnpm-lock.yaml"),
        "source_sha256": identity({name.as_posix(): entry(checkout, name) for name in names(checkout, True)}),
    }


def verify_sources(previous, current, recorded):
    """Require the original runtime and observation inputs on the current checkout."""
    require(all(previous.get(name) == current.get(name) for name in
                (previous.keys() | current.keys()) - ORCHESTRATION_FILES),
            "lifecycle continuation inputs changed outside the verifier entry and continuation files")
    product = {name.as_posix(): entry(ROOT, name) for name in names(ROOT, False)}
    for name in ORCHESTRATION_FILES:
        if previous.get(name) is None:
            product.pop(name, None)
        else:
            require(name in product and "sha256" in product[name], f"Missing verifier input: {name}")
            product[name]["sha256"] = previous[name]
    require(identity(product) == recorded["product_tree_sha256"]
            and source_identity(previous) == recorded["source_sha256"]
            and previous["Cargo.lock"] == current["Cargo.lock"] == recorded["cargo_lock_sha256"],
            "The product source or lockfile differs from the original lifecycle batch")
    require(git(ROOT, "rev-parse", "HEAD").decode().strip() == recorded["head"]
            and git(ROOT, "rev-parse", "HEAD:ng-gateway-ui").decode().strip() == recorded["gitlink"]
            and recorded["gitlink"] == recorded["ui"]["head"] and current_ui() == recorded["ui"],
            "The main or UI checkout differs from the original lifecycle batch")
    cargo = subprocess.check_output(["cargo", "-V"], cwd=ROOT, text=True, timeout=15).strip()
    require(toolchain() == recorded["compiler"] and cargo == recorded["cargo"],
            "The toolchain differs from the original lifecycle batch")


def original_batch(gate, sources, bindings, summarize_mapping):
    """Read a completed red outer command and its unchanged worker evidence."""
    gate = inside(gate)
    record_path = inside(gate / "terminal.json")
    outer_path = inside(gate / "outer-command-terminal.json")
    inputs_path = inside(gate / "workspace-inputs.json")
    record, outer, inputs = map(read_receipt, (record_path, outer_path, inputs_path))
    require(record["actual_formal_outer_exit_code"] == outer["exit_code"] == 1
            and record["command_state"] == outer["state"] == "FAILED"
            and record["same_source_ui_and_compiler"] is True
            and record["outer_command_terminal_sha256"] == digest(outer_path)
            and outer["argv"] == LIFECYCLE_COMMAND and outer["cwd"] == str(ROOT),
            "Continuation requires the original source-bound lifecycle outer failure")
    outer_log = verified_reference(outer["log"])
    verified_reference(outer["stderr"])
    origin = inside(record["worker"])
    require(origin.name == "lifecycle-performance" and Path(outer["target"]) in origin.parents,
            "The original worker escaped the lifecycle build target")
    report_path, terminal_path = (inside(origin / name) for name in ("report.json", "terminal.json"))
    report, terminal = map(read_receipt, (report_path, terminal_path))
    lines = outer_log.read_text().splitlines()
    require(terminal["exit_code"] == 1 and terminal["state"] == "FAILED"
            and terminal["argv"][1:] == ["-B", str(VERIFIER), "--contract", "lifecycle", "--worker", str(origin)]
            and terminal["target"] == outer["target"] and terminal["cwd"] == str(ROOT)
            and len(lines) == 2 and json.loads(lines[0]) == terminal
            and lines[1] == f"Performance receipts: {origin}"
            and not any(run[name] for run in (outer, terminal) for name in (
                "environment_stop", "external_signal", "runner_error", "unretired_group_members_after_leader_exit")),
            "The original worker did not retire as part of that failed outer command")
    verified_reference(terminal["log"])
    require(record["report_sha256"] == digest(report_path)
            and report["suite"] == "lifecycle" and report["scope"] == "paired_dynamic_host"
            and report["coverage"] == "incomplete" and report["profile"] == "release"
            and report["features"] == ["modbus"] and report["remaining"]
            and all(item.startswith(("fixed_dirty/1000 points and 100 changed", "fixed_dirty 1000/100:"))
                    for item in report["remaining"])
            and report["source_bindings_sha256"] == bindings
            and report["inputs_sha256"] == inputs["inputs_sha256"] and record["source"] == inputs["source"],
            "The original lifecycle run has another uncovered obligation or source")
    verify_sources(report["inputs_sha256"], sources, inputs["source"])
    measurements = inside(origin / "mapping-samples.stdout")
    cargo_events = inside(origin / "cargo-artifacts.stdout")
    executable, = {row["executable"] for row in build_events(cargo_events)
                    if row.get("reason") == "compiler-artifact" and row.get("executable")
                    and row["manifest_path"] == str(ROOT / "ng-gateway-bench/Cargo.toml")
                    and row["target"]["name"] == "sdk_mapping_profile" and row["target"]["kind"] == ["bin"]
                    and row["features"] == ["modbus"] and not row["profile"]["test"]}
    require(report["raw_measurements_sha256"] == digest(measurements)
            and report["cargo_events_sha256"] == digest(cargo_events)
            and report["artifact_sha256"] == digest(inside(executable))
            and summarize_mapping(measurements) == report["trials"],
            "The original SDK mapping benchmark samples or build evidence changed")
    evidence = {name: reference(path) for name, path in (
        ("outer_result", record_path), ("outer_terminal", outer_path), ("worker_terminal", terminal_path),
        ("report", report_path), ("inputs", inputs_path), ("mapping_samples", measurements),
        ("mapping_build", cargo_events), ("mapping_binary", Path(executable)),
    )}
    return origin, report, outer, evidence


def replay_other_workloads(origin, report, registry):
    """Recheck every raw receipt outside the change-only group."""
    def preparation(receipt, policy, sources):
        return collection_prepare.verify_preparation_pairs(receipt, policy, sources=sources, full=True)

    def zero_rules(receipt, policy, sources):
        return verify_zero_rules(receipt, policy, sources, suite="lifecycle")

    replays = (
        ("live_zero_rules", (ZERO_SCOPE,), ZERO_RECEIPT, zero_rules),
        (collection_prepare.SCOPE, (collection_prepare.SCOPE,), collection_prepare.LOCAL_RECEIPT, preparation),
        (MAPPING_SCOPE, (MAPPING_SCOPE,), MAPPING_RECEIPT, verify_mapping),
        ("delivery", DELIVERY_SCOPES, DELIVERY_RECEIPT, verify_delivery),
        (MONITOR_SCOPE, (MONITOR_SCOPE,), MONITOR_RECEIPT, verify_monitor),
        (SNAPSHOT_SCOPE, (SNAPSHOT_SCOPE,), SNAPSHOT_RECEIPT, verify_snapshot),
        (ABI_SCOPE, (ABI_SCOPE,), ABI_RECEIPT, verify_native_abi),
    )
    sources = report["inputs_sha256"]
    receipts = {}
    for field, scopes, name, replay in replays:
        artifact = reference(origin / name)
        result = replay(Path(artifact["path"]), registry, sources)
        require(result["complete"] and compact_performance(result) == report[field],
                f"The original {field} workload no longer passes raw replay")
        verified_reference(artifact)
        receipts.update(dict.fromkeys(scopes, artifact))
    return receipts


def previous_dirty(origin, report, registry):
    """Bind the original change-only cohort and preserve its rejected window."""
    artifact = reference(origin / dirty.RECEIPT)
    index = read_receipt(Path(artifact["path"]))
    roster = dirty.shapes(registry)
    original_rows = report["dirty"]["observations"]
    require(index["shapes"] == roster and index["pairs"] == registry["comparison"]["minimum_pairs"]
            and index["pairs"] == 5 and not index.get("retained_fixed")
            and [{name: row[name] for name in SHAPE_FIELDS} for row in original_rows] == roster,
            "The original change-only run did not register the exact lifecycle workload matrix")
    retained_rows = [row for row in original_rows if row["complete"]]
    rejected, = [row for row in original_rows if not row["complete"]]
    require(all(rejected[name] == value for name, value in COORDINATE.items()),
            "Only a failure of the registered 1,000/100 cohort can be continued")
    failed, = [(pair["pair"], role, outcome["detail"])
               for pair in rejected["pairs"] for role, outcome in pair["results"].items()
               if outcome["state"] == "FAILED"]
    require(failed[1] == "baseline" and failed[2].startswith(COLLECTOR_FAILURE),
            "The original 1,000/100 rejection is not a baseline collector failure")
    try:
        dirty.verify_dirty_pairs(Path(artifact["path"]), registry, report["inputs_sha256"], suite="lifecycle")
    except ValueError as error:
        require(str(error) == failed[2], f"The original change-only replay failed elsewhere: {error}")
    else:
        raise ValueError("The original change-only replay did not reproduce the rejected collector window")
    work = inside(origin / dirty.DIRECTORY)
    retained_index = {**index, "shapes": [shape for shape in roster if shape != COORDINATE]}
    recomputed = dirty.make_observations(work, retained_index, registry, replay=True)
    require(all(dirty.complete_observation(row, index["pairs"]) for row in recomputed)
            and [compact_performance(row) for row in recomputed] == retained_rows,
            "A change-only coordinate outside 1,000/100 did not independently replay")
    old_windows = []
    previous_end = None
    for pair in rejected["pairs"]:
        for role in dirty.execution_order(pair["pair"]):
            folder = inside(work / f"{dirty.coordinate(COORDINATE)}-{pair['pair']}-{role}")
            raw = reference(folder / f"{role}-terminal.json")
            previous_end = ordered_measurement_end(read_receipt(Path(raw["path"])), previous_end)
            old_windows.append({
                "pair": pair["pair"], "role": role, "process": raw,
                "result": pair["results"][role],
                "inputs": [reference(folder / name) for name in (
                    f"{role}.json", f"{role}/start.prom", f"{role}/end.prom", f"{role}/ingress.tsv",
                    f"{role}/dirty-delivery.tsv", f"{role}/channel-1-peer.jsonl", "broker/lane-0.jsonl",
                )],
            })
    return index, recomputed, {"original": artifact, "rejected": rejected, "windows": old_windows}


def measure_new_cohort(directory, index, registry, previous_end):
    """Use the original pinned Release binaries, workload and peers in a new broker session."""
    work = directory / dirty.DIRECTORY
    work.mkdir()
    new_index = {**index, "shapes": [COORDINATE]}
    new_index.pop(dirty.BASELINE_INPUT_LOSS_RESAMPLES, None)
    recipe = dirty.recipe_for(registry)
    pairs = []
    with dirty.mosquitto(work / "mosquitto") as port:
        new_index["broker_port"] = port
        for number in range(1, new_index["pairs"] + 1):
            order = dirty.execution_order(number)
            results = {}
            for role in order:
                folder = work / f"{dirty.coordinate(COORDINATE)}-{number}-{role}"
                try:
                    outcome = dirty.observe_round(folder, new_index, role, COORDINATE, recipe)
                except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                    outcome = {"state": "FAILED", "detail": str(error)}
                terminal = read_receipt(inside(folder / f"{role}-terminal.json"))
                require(not terminal["unretired_group_members_after_leader_exit"]
                        and terminal["state"] in ("PASSED", "FAILED"),
                        "The resumed benchmark failed to retire before the next window")
                previous_end = ordered_measurement_end(terminal, previous_end)
                results[role] = outcome
                print(f"1,000/100 pair {number} {role} {outcome['state']}", flush=True)
            pairs.append({"pair": number, "order": order, "results": results})
    save(directory / "fresh-fixed-dirty-receipt.json", new_index)
    measured = dirty.paired_scope(COORDINATE, pairs, registry, require_confirmed_rate=True)
    if dirty.complete_observation(measured, index["pairs"]):
        replayed, = dirty.make_observations(work, new_index, registry, replay=True)
        require(replayed == measured, "The new 1,000/100 cohort differed during independent replay")
    return measured


def run_resume(directory, gate, registry, sources, required, bindings, summarize_mapping):
    """Record a fresh 1,000/100 cohort without changing any original physical result."""
    origin, original, outer, evidence = original_batch(gate, sources, bindings, summarize_mapping)
    benchmark = verified_reference(evidence["mapping_binary"])
    pinned_benchmark = directory / "original-mapping-binary"
    os.link(benchmark, pinned_benchmark)
    require(digest(pinned_benchmark) == original["artifact_sha256"], "The original mapping benchmark changed during pinning")
    evidence["mapping_binary"] = reference(pinned_benchmark)
    receipts = replay_other_workloads(origin, original, registry)
    index, retained, old_dirty = previous_dirty(origin, original, registry)
    for key, variable in (("peer", PEER_ENV), ("validator", VALIDATOR_ENV)):
        supplied = os.environ.get(variable)
        if supplied:
            require(Path(supplied).resolve(strict=True) == Path(index["inputs"][key]["path"]),
                    f"The supplied {key} differs from the original lifecycle executable")
    print("lifecycle original unaffected workloads verified; measuring five new 1,000/100 pairs", flush=True)
    fresh = measure_new_cohort(directory, index, registry, outer["monotonic_ns"]["end"])
    for item in (*evidence.values(), *receipts.values(), old_dirty["original"]):
        verified_reference(item)
    for window in old_dirty["windows"]:
        verified_reference(window["process"])
        for raw in window["inputs"]:
            verified_reference(raw)
    for products in index["products"].values():
        for image in products.values():
            verified_reference(image)
    require(sources == workspace_inputs(directory / "source-tree-completed", required)
            and bindings == source_bindings_identity(), "The lifecycle continuation inputs changed during measurement")
    verify_sources(original["inputs_sha256"], sources, read_receipt(Path(evidence["inputs"]["path"]))["source"])
    rows = iter(retained)
    combined = dirty.summary(index, [fresh if shape == COORDINATE else next(rows)
                                     for shape in index["shapes"]], registry)
    raw = directory / "resumed-dirty-receipt.json"
    save(raw, {"schema_version": 1, **old_dirty,
               "fresh": reference(directory / "fresh-fixed-dirty-receipt.json")})
    remaining = [] if combined["complete"] else [
        f"fixed_dirty/1000 points and 100 changed: {fresh['thermally_matched_pairs']}/5 comparable pairs, "
        f"commit ratio {fresh['throughput_ratio']}, MQTT confirmation ratio {fresh['confirmed_throughput_ratio']}",
    ]
    remaining.extend(f"fixed_dirty/1000 points and 100 changed pair {pair['pair']} {role}: {outcome['detail']}"
                     for pair in fresh["pairs"] for role, outcome in pair["results"].items()
                     if outcome["state"] == "FAILED")
    if combined["complete"]:
        all_receipts = {**receipts, **dict.fromkeys(dirty.SCOPES, reference(raw))}
        require(all_receipts.keys() == registry["workloads"].keys(), "A registered workload lacks raw lifecycle evidence")
        save(directory / "paired-measurements.json", {
            "candidate_source_sha256": source_identity(sources),
            "baseline_source_sha256": REFERENCE["freeze_sha256"], "profile": "release",
            "workloads": {name: {"receipt": artifact["path"], "sha256": artifact["sha256"]}
                          for name, artifact in all_receipts.items()},
        })
    write_report(directory, {**original, "inputs_sha256": sources, "coverage": "incomplete" if remaining else "complete",
                 "dirty": compact_performance(combined), "remaining": remaining,
                 "resumption": {"original": evidence, "replayed_workloads": receipts,
                                "change_only": reference(raw), "new_coordinate": COORDINATE}})
    print(f"lifecycle continuation 1,000/100: {fresh['thermally_matched_pairs']}/5 comparable pairs", flush=True)
    return int(bool(remaining))
