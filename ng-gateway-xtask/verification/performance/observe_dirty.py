"""Run sparse and fixed change workloads through both original dynamic Gateways."""

from fractions import Fraction
from hashlib import sha256
import json
from math import isfinite
import os
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys
import tomllib

from build_receipt import source_identity, toolchain, workspace_inputs
from performance.paired_receipt import FROZEN_PRODUCT
from check import ROOT, digest, require
from execution import MAXIMUM_LOG_BYTES, ordered_measurement_end, save
from performance.reference_history import verify_frozen_ancestor, verify_frozen_product
from performance.dirty import verify_dirty
from performance.mqtt_fanout import MAX_LANE_RECORDS, SCALED_LANE_RECORDS, SCALED_PENDING_PACKETS
from performance.observe_delivery import (
    MOSQUITTO, RELAY, THINGSBOARD, compare_builds, mosquitto, observer_inputs as delivery_inputs, queue_windows,
    relay, relay_command,
)
from performance.observe_mapped_json import compare, execution_order, recipe_for
from performance.observe_zero_rules import (
    BENCHMARK_INPUTS,
    BENCHMARK, MODBUS_IMAGE, REGISTRY, artifact, baseline_build_environment, build, collect,
    collector_counts, read_run,
    installed_role, release_profile, selection_contract, verify_build, workbook,
)
from performance.paired_receipt import FROZEN_OBSERVATION_FEATURE, inside, read_receipt, verified_executable, verified_reference
from performance.stage_observer import baseline_sources, cancellation_repair_patch, stage_baseline

SCOPES = ("sparse_dirty", "fixed_dirty")
DIRECTORY = "change-only"
RECEIPT = "dirty-receipt.json"
MQTT_CONFIRMATION_TOLERANCE = Path(__file__).with_name("mqtt-confirmation-tolerance.json")
COLLECTION_CANCELLATION_POLICY = Path(__file__).with_name("collection-fixed-dirty-cancellation.json")
FIXED_REUSE_ENV = "NG_GATEWAY_CURRENT_FIXED_OBSERVATIONS"
OBSERVER = "ng-gateway-core/src/dirty_observation.rs"
RELAY_SHAPE = {"destinations": 1, "slow_ack_delay_ms": 0}
IMAGES = {"image": MODBUS_IMAGE, "thingsboard": THINGSBOARD}
BASELINE_INPUT_LOSS_SCOPE = ("fixed_dirty", 10_000, 100)
BASELINE_INPUT_LOSS_RESAMPLES = "baseline_input_loss_resamples"
BASELINE_COLLECTOR_RESAMPLES = "baseline_collector_failure_resamples"
HELD_REGISTER_TIMEOUT = "Error: Timed out waiting for an actual held-register response from the original peer"


def shapes(registry):
    """Expand the approved explicit sizes and change counts."""
    workloads = registry["workloads"]
    sparse = workloads["sparse_dirty"]["changed_points_per_batch"]
    point_count = workloads["zero_rules"]["baseline_topology"]["points"]
    fixed = workloads["fixed_dirty"]
    return ([{"scope": "sparse_dirty", "points": point_count, "changed": changed} for changed in sparse]
            + [{"scope": "fixed_dirty", "points": points, "changed": changed}
               for points in fixed["configured_points"] for changed in fixed["changed_points_per_batch"]])


def coordinate(shape):
    return f"{shape['scope']}-{shape['points']}-{shape['changed']}"


def baseline_method(registry, requested, suite):
    """Bind the collection comparison to its two approved coordinates before either build is selected."""
    require(suite in {"foundation", "lifecycle", "collection"}, "Unknown dirty performance suite")
    if suite != "collection":
        return None
    method = read_receipt(COLLECTION_CANCELLATION_POLICY)
    repaired = [{"scope": "fixed_dirty", "points": 100_000, "changed": count} for count in (1, 100)]
    require(method == {"id": "collection-fixed-dirty-100000-cancellation",
                       "baseline_commit": registry["baseline_reference"]["gateway_commit"],
                       "patch_sha256": digest(cancellation_repair_patch(registry)), "coordinates": repaired}
            and all(type(row["changed"]) is int and type(row["points"]) is int for row in method["coordinates"]),
            "The collection fixed-change cancellation policy differs from its approved source or coordinates")
    return {**method, "policy_sha256": digest(COLLECTION_CANCELLATION_POLICY),
            "selection": {coordinate(shape): "baseline-repaired" if shape in repaired else "baseline"
                          for shape in requested}}


def dirty_variants(method):
    """The original build anchors the comparison; add the corrected image only when selected."""
    if method and "baseline-repaired" in method["selection"].values():
        return ("baseline", "baseline-repaired")
    return ("baseline",)


def verify_baseline_method(index, registry, requested, suite):
    expected = baseline_method(registry, requested, suite)
    if expected is None:
        matches = "baseline_method" not in index
    else:
        actual = index.get("baseline_method")
        matches = actual == expected and all(type(row["changed"]) is int and type(row["points"]) is int
                                             for row in actual["coordinates"])
    require(index.get("suite", "foundation") == suite and type(index["schema_version"]) is int
            and index["schema_version"] == (3 if expected else 2) and matches,
            "Dirty receipt substituted a baseline method or assigned it to another coordinate")
    return expected


def approved_baseline_limits(registry, *, suite="foundation"):
    """Read the three approved original baseline limitations for this acceptance run."""
    require(suite in ("foundation", "lifecycle", "collection"), "Unknown fixed-change performance suite")
    if suite == "collection":
        return {}
    approval = registry.get("fixed_dirty_baseline_limits")
    if approval is None:
        return {}
    expected = {(10_000, 1): 3, (100_000, 1): 1, (100_000, 100): 0}
    rows = approval["coordinates"]
    limits = {(row["points"], row["changed"]): row for row in rows}
    require(len(rows) == len(limits) == len(expected)
            and {key: row["original_valid_pairs"] for key, row in limits.items()} == expected
            and all(row["original_failure"] for row in rows)
            and approval["original_baseline_commit"] == registry["baseline_reference"]["gateway_commit"],
            "The original fixed-change baseline limits differ from the approved coordinates")
    for row in rows:
        subset = row["original_pair_subset"]
        require(subset.keys() == {"throughput_ratio", "confirmed_throughput_ratio"}
                and (all(type(value) in (int, float) and isfinite(value) and value > 0 for value in subset.values())
                     if row["original_valid_pairs"] else all(value is None for value in subset.values())),
                "The original fixed-change subset has invalid throughput data")
    commit = approval["frozen_candidate_commit"]
    require(commit == FROZEN_PRODUCT,
            "The fixed-change approval is for another frozen product")
    verify_frozen_ancestor(commit)
    return limits


def candidate_scope(shape, limit, rounds, minimum):
    """Qualify a limited coordinate using only real candidate windows."""
    valid = []
    for sample in rounds:
        actual = sample["results"]["candidate"]
        if actual["state"] == "PASSED":
            temperatures = [actual["resources"][edge]["thermal_state"] for edge in ("start", "end")]
            if all(temperatures) and temperatures[0] == temperatures[1]:
                valid.append(actual)
    medians = None
    if valid:
        medians = {
            "committed_points_per_second": float(median(
                Fraction(row["accepted_points"] * 10**9, row["window_ns"]) for row in valid)),
            "mqtt_confirmed_points_per_second": float(median(
                Fraction(row["confirmed_dirty_points"] * 10**9, row["window_ns"]) for row in valid)),
            "subsequent_value_replacements": median(len(row["superseded_ids"]) for row in valid),
            "ending_rss_bytes": median(row["resources"]["end"]["rss_bytes"] for row in valid),
            "ending_threads": median(row["resources"]["end"]["threads"] for row in valid),
            "ending_file_descriptors": median(row["resources"]["end"]["open_file_descriptors"] for row in valid),
        }
    original_pairs = limit["original_valid_pairs"]
    return {
        **shape, "baseline_status": "limited", "original_valid_pairs": original_pairs,
        "original_failure": limit["original_failure"], "thermally_matched_pairs": original_pairs,
        "original_pair_subset": {"valid_pairs": original_pairs, **limit["original_pair_subset"]},
        "throughput_ratio": None, "confirmed_throughput_ratio": None, "candidate_rounds": rounds,
        "successful_candidate_rounds": len(valid), "candidate_medians": medians,
        "complete": len(valid) == len(rounds) and len(valid) >= minimum,
    }


def confirmation_minimum(shape, target):
    """Select the named release tolerance only for its measured SDK and coordinate."""
    tolerance = read_receipt(MQTT_CONFIRMATION_TOLERANCE)
    if shape["scope"] != "fixed_dirty" or (
        shape["points"], shape["changed"]
    ) != (tolerance["points"], tolerance["changed"]):
        return target
    floor = tolerance["minimum_retained_percent"]
    require(type(floor) is int and 0 < floor < target, "Invalid independent MQTT retention floor")
    with (ROOT / "ng-gateway-sdk/Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["package"]["version"]
    return floor if version == tolerance["sdk_version"] else target


def paired_scope(shape, pairs, registry, *, require_confirmed_rate):
    """Compare committed points and independently confirmed changes in matched windows."""
    result = {**shape, **compare(pairs, registry["comparison"])}
    rates = []
    for pair in pairs:
        if pair["thermal_match"]:
            baseline, candidate = (pair["results"][role] for role in ("baseline", "candidate"))
            rates.append((Fraction(baseline["confirmed_dirty_points"], baseline["window_ns"]),
                          Fraction(candidate["confirmed_dirty_points"], candidate["window_ns"])))
    confirmed = None
    if rates:
        reference = median(base for base, _ in rates)
        if reference > 0:
            confirmed = median(candidate for _, candidate in rates) / reference
    result["confirmed_throughput_ratio"] = float(confirmed) if confirmed is not None else None
    if require_confirmed_rate:
        comparison = registry["comparison"]
        target = comparison["throughput_retained_percent_minimum"]
        floor = confirmation_minimum(shape, target)
        supported = sum(base > 0 and candidate * 100 >= base * floor for base, candidate in rates)
        if confirmed is None or len(rates) < comparison["minimum_pairs"]:
            verdict = "insufficient_evidence"
        elif confirmed * 100 >= target:
            verdict = "target_met"
        elif confirmed * 100 < floor:
            verdict = "below_minimum"
        elif supported * 2 <= len(rates):
            verdict = "insufficient_pair_support"
        else:
            verdict = "within_release_tolerance"
        result["mqtt_confirmation_policy"] = {
            "target_percent": target, "minimum_percent": floor, "matched_pairs": len(rates),
            "pairs_at_minimum": supported, "verdict": verdict,
        }
        result["meets_minimum_confirmed_throughput"] = verdict in ("target_met", "within_release_tolerance")
        result["complete"] &= result["meets_minimum_confirmed_throughput"]
    return result


def relay_shape(shape):
    limit = {"max_lane_records": SCALED_LANE_RECORDS} if shape["changed"] == 100 else {}
    return {**RELAY_SHAPE, **limit, "max_pending_packets": SCALED_PENDING_PACKETS}


def observer_inputs(registry, *, suite="foundation"):
    inputs = delivery_inputs(registry) | {
        Path(__file__).resolve(), REGISTRY, MQTT_CONFIRMATION_TOLERANCE, *BENCHMARK_INPUTS, BENCHMARK.with_name("dirty.py"),
        Path(__file__).with_name("stage_observer.py"),
    }
    if suite == "collection":
        inputs.update((COLLECTION_CANCELLATION_POLICY, cancellation_repair_patch(registry)))
    return inputs


def workbooks(work, points, *, prepare):
    """Use the registered full physical topology for both change rates."""
    group = 1000 if points == 1000 else 10_000
    rows = []
    for channel in range(1, points // group + 1):
        path = work / f"{points}-channel-{channel}.xlsx"
        if prepare:
            workbook(path, channel, group)
        rows.append({"channel": channel, "point_rows": group, **artifact(path)})
    return rows


def plan_for(work, index, role, shape, recipe, relay_ready):
    variant = (index["baseline_method"]["selection"][coordinate(shape)]
               if role == "baseline" and index.get("suite") == "collection" else role)
    products, inputs = index["products"][variant], index["inputs"]
    return {
        "source_sha256": index["source_sha256"][variant], "host": products["host"], "image": products["image"],
        **(installed_role(role) if index.get("schema_version") in (2, 3) else selection_contract(index)),
        "points": shape["points"], **recipe, "align_peer_start": True, "runtime_storage_bytes": 512 * 1024 * 1024,
        "peer": inputs["peer"], "validator": inputs["validator"], "channels": inputs["workbooks"][str(shape["points"])],
        "dirty": {**shape, "image": products["thingsboard"], "ports": relay_ready["ports"],
                  "client_prefix": "foundation" + sha256(str(work).encode()).hexdigest()[:16], "acks": str(work / "broker")},
    }


def read_round(work, index, role, shape, recipe, *, measured=None, frozen_tools=None):
    """Match the original terminal and the independently retired broker relay."""
    port = index["broker_port"]
    mqtt = read_receipt(work / "relay-ready.json")
    terminal = read_receipt(work / "relay-terminal.json")
    observer = relay_shape(shape)
    relay_runner = RELAY if frozen_tools is None else frozen_tools["mqtt_fanout.py"]
    require(terminal == {"argv": relay_command(work / "broker", port, observer, runner=relay_runner),
                         "pid": mqtt["pid"], "exit_code": 0}
            and mqtt["broker_port"] == port and mqtt["slow_ack_delay_ms"] == 0 and len(mqtt["ports"]) == 1
            and mqtt["max_lane_records"] == observer.get("max_lane_records", MAX_LANE_RECORDS)
            and mqtt["max_pending_packets"] == observer["max_pending_packets"]
            and type(mqtt["ports"][0]) is int and 0 < mqtt["ports"][0] < 65536,
            "The original independent change-only relay did not retire normally")
    if measured is None:
        plan = plan_for(work, index, role, shape, recipe, mqtt)
        benchmark = BENCHMARK if frozen_tools is None else frozen_tools["admit-workbooks.mjs"]
        measured = read_run(work, role, plan, recipe["observation"], benchmark=benchmark)
    output = work / role
    report = read_receipt(output / "report.json")
    trace = output / "dirty-delivery.tsv"
    require(report["dirty_sha256"] == digest(trace), "Original dirty source and queue observation changed")
    original = read_receipt(output / "sqlite-readback.json")
    coordinates = {row["id"]: len(row["roster"]) for row in report["channels"]}
    require(len(original) == len(coordinates) and all(
        row["devices"] == coordinates[row["channel_id"]] and row["points"] == row["devices"] * 1000 for row in original)
        and sum(row["points"] for row in original) == shape["points"],
        "The dirty workload used a different durable topology")
    queue_path = output / "delivery-queues.json"
    queue = read_receipt(queue_path)
    if frozen_tools is not None:
        require("drainedAckBytes" not in queue and "dirty_queue_sha256" not in report,
                "A frozen dirty receipt unexpectedly selects the current drain boundary")
        drained_ack_bytes = None
    else:
        require(report["dirty_queue_sha256"] == digest(queue_path), "Original dirty queue snapshots changed")
        drained_ack_bytes, = queue["drainedAckBytes"]
    apps = [row["id"] for row in queue["apps"]]
    require(len(apps) == 1, "The dirty workload needs one original application owner")
    physical = work / "broker/lane-0.jsonl"
    facts = verify_dirty(output, physical, report, shape, recipe["observation"], measured["ingress"],
                         read_receipt(output / "dirty-points.json"), drained_ack_bytes=drained_ack_bytes,
                         typed_submissions=role == "candidate" and frozen_tools is None)
    formal = queue_windows(queue, apps, [facts["acknowledged_deliveries"]])
    return {
        "state": "PASSED", "exit_code": 0, "resources": measured["process"],
        "ingress": measured["ingress"], "collectors": measured["collectors"], "queues": formal,
        "resident_owners": measured["resident_owners"], "dirty_sha256": report["dirty_sha256"],
        "broker_sha256": digest(physical), "ingress_sha256": measured["ingress_sha256"], **facts,
    }


def observe_round(work, index, role, shape, recipe):
    work.mkdir()
    with relay(work, index["broker_port"], relay_shape(shape)) as mqtt:
        plan = plan_for(work, index, role, shape, recipe, mqtt)
        measured = collect(work, role, plan, recipe["observation"])
    return read_round(work, index, role, shape, recipe, measured=measured)


def input_loss_shape(shape):
    return (shape["scope"], shape["points"], shape["changed"]) == BASELINE_INPUT_LOSS_SCOPE


def baseline_input_loss(work, index, shape, recipe):
    """Authenticate the frozen baseline's measured silence before admitting a replacement pair."""
    terminal_path = work / "baseline-terminal.json"
    terminal = read_receipt(terminal_path)
    plan_path, output = work / "baseline.json", work / "baseline"
    require(terminal["state"] == "FAILED" and type(terminal["exit_code"]) is int and terminal["exit_code"] == 1
            and not any(terminal[key] for key in ("external_signal", "environment_stop", "runner_error",
                                                    "unretired_group_members_after_leader_exit"))
            and terminal["argv"] == ["node", str(BENCHMARK), str(plan_path), str(output)]
            and terminal["cwd"] == str(ROOT) and terminal["target"] == str(ROOT / "target")
            and verified_reference(terminal["log"]) == work / "baseline.stdout",
            "Baseline took another path or still owns resources")
    stderr = verified_reference(terminal["stderr"])
    require(stderr == work / "baseline.stderr" and stderr.stat().st_size <= MAXIMUM_LOG_BYTES
            and HELD_REGISTER_TIMEOUT in stderr.read_text().splitlines(),
            "Baseline did not report the physical input-loss boundary")
    mqtt = read_receipt(work / "relay-ready.json")
    relay_terminal_path = work / "relay-terminal.json"
    require(read_receipt(relay_terminal_path) == {
                "argv": relay_command(work / "broker", index["broker_port"], relay_shape(shape)),
                "pid": mqtt["pid"], "exit_code": 0},
            "Baseline relay has no corresponding retired process")
    plan = plan_for(work, index, "baseline", shape, recipe, mqtt)
    require(read_receipt(plan_path) == {"role": "baseline", **plan},
            "Baseline stall belongs to a different registered workload")
    channel = read_receipt(output / "channel-1-applied.json")
    require(len(channel["roster"]) == shape["points"] // 1000
            and channel["workbook_sha256"] == plan["channels"][0]["sha256"],
            "Baseline stall lost the installed workload")
    start_path, end_path = output / "start.prom", output / "end.prom"
    start, end = (collector_counts(path, {channel["id"]}) for path in (start_path, end_path))
    success = start[channel["id"], "success"]
    require(success > 0 and start == end, "Baseline made progress in the registered measuring window")
    trace = output / "channel-1-peer.jsonl"
    require(trace.stat().st_size <= MAXIMUM_LOG_BYTES, "Baseline peer trace exceeds its evidence size limit")
    reads = 0
    with trace.open() as stream:
        for line in stream:
            row = json.loads(line)
            require(not row.get("held") and row.get("writes", 0) == 0,
                    "Baseline peer performed a physical hold or write")
            reads += row.get("function") == 3
    require(reads > 0, "Baseline peer never received real traffic")
    return {"state": "FAILED", "exit_code": 1, "detail": HELD_REGISTER_TIMEOUT,
            "successful_collector_cycles_at_start": success, "successful_collector_cycles_at_end": success,
            "raw_sha256": {path.name: digest(path) for path in (terminal_path, stderr, relay_terminal_path,
                                                                start_path, end_path, trace)}}


def original_collector_failure(work, index, shape, recipe):
    """Corroborate an invalid frozen 1,000/100 window with the admitted input and normal retirement."""
    require(index.get("suite", "foundation") in {"foundation", "collection"}
            and (index.get("suite") != "collection" or index["baseline_method"]["selection"][coordinate(shape)] == "baseline"),
            "Dirty collector remeasurement requires the original frozen reference")
    mqtt_file = work / "relay-ready.json"
    relay_file = work / "relay-terminal.json"
    mqtt, broker = read_receipt(mqtt_file), read_receipt(relay_file)
    require(broker == {"argv": relay_command(work / "broker", index["broker_port"], relay_shape(shape)),
                       "pid": mqtt["pid"], "exit_code": 0}
            and mqtt["broker_port"] == index["broker_port"] and mqtt["slow_ack_delay_ms"] == 0
            and len(mqtt["ports"]) == 1, "The rejected original dirty reference lost its independent broker")
    plan = plan_for(work, index, "baseline", shape, recipe, mqtt)
    observed = read_run(work, "baseline", plan, recipe["observation"], original_collector_failure=True)
    require(observed["state"] == "FAILED", "Original collector fault was not reproduced from the live counters")
    return {"state": "FAILED", "exit_code": 0, "detail": "Original frozen reference had a measured collector failure",
            "collectors": observed["collectors"], "real_modbus_reads": observed["real_modbus_reads"],
            "raw_sha256": {path.name: digest(path) for path in
                           (relay_file, mqtt_file, work / "baseline-terminal.json", work / "baseline.json",
                            work / "baseline" / "ingress.tsv")}}


def reference_fault(shape, suite):
    if input_loss_shape(shape):
        return BASELINE_INPUT_LOSS_RESAMPLES, "discarded_baseline_input_loss", baseline_input_loss
    if suite in {"foundation", "collection"} and (shape["scope"], shape["points"], shape["changed"]) == ("fixed_dirty", 1000, 100):
        return BASELINE_COLLECTOR_RESAMPLES, "discarded_original_collector_failure", original_collector_failure
    return None


def make_observations(work, index, registry, *, replay):
    """Observe registered workloads, retaining invalid baseline input without scoring it."""
    recipe = recipe_for(registry)
    limits = approved_baseline_limits(registry, suite=index.get("suite", "foundation"))
    measurements, traces = [], set()
    previous_end = None
    suite = index.get("suite", "foundation")
    faults = {coordinate(shape): reference_fault(shape, suite) for shape in index["shapes"]}
    resamples = {field: index.get(field, {}) for field in (BASELINE_INPUT_LOSS_RESAMPLES, BASELINE_COLLECTOR_RESAMPLES)}
    pair_names = {str(pair) for pair in range(1, index["pairs"] + 1)}
    for kind, windows in resamples.items():
        require(isinstance(windows, dict)
                and all(key in pair_names and type(count) is int and count > 0 for key, count in windows.items())
                and (not windows or replay and any(fault and fault[0] == kind for fault in faults.values())),
                "Invalid baseline input-loss replacement roster")
    require(sum(sum(windows.values()) for windows in resamples.values()) <= index["pairs"],
            "Baseline reference replacement windows exceed their fixed cap")
    retry_folders = set()
    resampling_capacity = index["pairs"]

    def attempt_roles(shape, pair, order, attempt, *, fault_reader, recorded_loss):
        nonlocal previous_end
        results = {}
        for role in order:
            suffix = "" if attempt == 1 else f"-attempt-{attempt}"
            folder = work / f"{coordinate(shape)}-{pair}{suffix}-{role}"
            if suffix:
                retry_folders.add(folder)
            try:
                if replay:
                    folder = inside(folder)
                    terminal = read_receipt(folder / f"{role}-terminal.json")
                    previous_end = ordered_measurement_end(terminal, previous_end)
                    actual = (fault_reader(folder, index, shape, recipe) if recorded_loss and role == "baseline"
                              else read_round(folder, index, role, shape, recipe))
                else:
                    actual = observe_round(folder, index, role, shape, recipe)
                if actual["state"] == "PASSED":
                    for key in ("dirty_sha256", "broker_sha256", "ingress_sha256"):
                        require(actual[key] not in traces, f"Reused original dirty observation: {key}")
                        traces.add(actual[key])
            except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                if replay:
                    raise
                actual = {"state": "FAILED", "detail": str(error).replace(str(work) + "/", "")}
                if fault_reader is not None and role == "baseline":
                    try:
                        actual = fault_reader(folder, index, shape, recipe)
                    except (KeyError, OSError, TypeError, ValueError):
                        # Keep the original failure when it lacks authenticated input-loss evidence.
                        pass
            results[role] = actual
            if not replay:
                label = "round" if len(order) == 1 else "pair"
                print(f"{coordinate(shape)} {label} {pair}{suffix} {role} {actual['state']} "
                      f"{actual.get('detail', '')}", file=sys.stderr, flush=True)
        return results

    for shape in index["shapes"]:
        limit = limits.get((shape["points"], shape["changed"])) if shape["scope"] == "fixed_dirty" else None
        fault = faults[coordinate(shape)]
        fault_reader = fault[2] if fault else None
        windows = resamples[fault[0]] if fault else {}
        pairs, discarded = [], []
        for pair in range(1, index["pairs"] + 1):
            order = ["candidate"] if limit else execution_order(pair)
            recorded_count = windows.get(str(pair), 0)
            attempt = 1
            while True:
                recorded_loss = replay and attempt <= recorded_count
                results = attempt_roles(shape, pair, order, attempt,
                                        fault_reader=fault_reader, recorded_loss=recorded_loss)
                replaceable = (fault is not None and results["baseline"]["state"] == "FAILED"
                               and "raw_sha256" in results["baseline"]
                               and results["candidate"]["state"] == "PASSED")
                if recorded_loss:
                    require(replaceable, "Recorded baseline input loss no longer matches the executed pair")
                used = sum(sum(history.values()) for history in resamples.values())
                if not (recorded_loss or (not replay and replaceable and used < resampling_capacity)):
                    break
                candidate = results["candidate"]
                discarded.append({"pair": pair, "attempt": attempt, "order": order,
                                  "baseline": results["baseline"], "candidate": {
                                      name: candidate[name] for name in ("state", "ingress_sha256", "dirty_sha256", "broker_sha256")
                                  }})
                if not replay:
                    windows[str(pair)] = attempt
                attempt += 1
            pairs.append({"round" if limit else "pair": pair, "order": order, "results": results})
            if any(result["state"] != "PASSED" for result in results.values()):
                break
        if limit:
            measurements.append(candidate_scope(shape, limit, pairs, registry["comparison"]["minimum_pairs"]))
            continue
        measured = paired_scope(shape, pairs, registry, require_confirmed_rate=shape["scope"] == "fixed_dirty")
        if discarded:
            measured[fault[1]] = discarded
        measurements.append(measured)
        if not replay and shape == index["shapes"][0] and len(pairs) == 1 and any(
            side["state"] != "PASSED" for side in pairs[-1]["results"].values()
        ):
            break
    if replay:
        require(retry_folders == set(work.glob("fixed_dirty-*-attempt-*-*")),
                "Baseline input-loss replay omitted one or more recorded attempts")
    else:
        index.update((kind, windows) for kind, windows in resamples.items() if windows)
    return measurements


def complete_observation(row, count):
    rounds = row["candidate_rounds"] if row.get("baseline_status") == "limited" else row["pairs"]
    return (row["complete"] and len(rounds) == count
            and all(outcome["state"] == "PASSED" for sample in rounds for outcome in sample["results"].values()))


def summary(index, observations, registry):
    report = {
        "suite": index.get("suite", "foundation"), "scope": list(SCOPES), "profile": registry["host_profile"],
        "source_sha256": index["source_sha256"]["candidate"], "baseline_commit": index["baseline_commit"],
        "baseline_source_sha256": index["source_sha256"]["baseline"], "compiler": index["compiler"],
        "baseline_overlay_sha256": index["baseline_overlay_sha256"], "machine": index["machine"],
        "cargo_events_sha256": index["cargo_events_sha256"], "observations": observations,
        "products": {role: {name: part["sha256"] for name, part in refs.items()}
                     for role, refs in index["products"].items()},
        "complete": (index["shapes"] == shapes(registry) and len(observations) == len(index["shapes"])
                     and all(complete_observation(row, index["pairs"]) for row in observations)),
    }
    if method := index.get("baseline_method"):
        report["baseline_method"] = method
        report["baseline_variants"] = {
            name: {"effective_source_sha256": index["baseline_overlay_sha256"] if name == "baseline"
                   else index["source_sha256"][name], "artifacts": report["products"][name],
                   "cargo_events_sha256": index["cargo_events_sha256"][name],
                   "cancellation_patch_sha256": method["patch_sha256"] if name == "baseline-repaired" else None}
            for name in report["products"] if name != "candidate"
        }
        report["observations"] = [{**row, "baseline_variant": method["selection"][coordinate(row)]}
                                  for row in observations]
    return report


def verify_dirty_pairs(receipt, registry, sources, *, suite="foundation"):
    """Recompute the registered coordinates on this suite's exact host and image pairs."""
    work = inside(receipt.parent / DIRECTORY)
    index = read_receipt(receipt)
    require(index.get("suite", "foundation") == suite, "Dirty observations belong to another acceptance suite")
    all_shapes = shapes(registry)
    retained = index.get("retained_fixed")
    if retained:
        require(suite == "foundation", "lifecycle requires current fixed-change windows")
        verify_frozen_product(registry["fixed_dirty_baseline_limits"]["frozen_candidate_commit"])
    requested = [shape for shape in all_shapes if shape["scope"] == "sparse_dirty"] if retained else all_shapes
    method = verify_baseline_method(index, registry, requested, suite)
    require(index["shapes"] == requested and all(type(row["points"]) is int and type(row["changed"]) is int
                                                 for row in index["shapes"]) and index["broker"] == MOSQUITTO
            and type(index["pairs"]) is int and index["pairs"] >= registry["comparison"]["minimum_pairs"]
            and index["machine"] == platform.machine() and index["compiler"] == toolchain()
            and 0 < index["broker_port"] < 65536, "Dirty observations lack the registered matrix or toolchain")
    local = index["inputs_sha256"]
    require(set(local) <= sources.keys() and all(sources[name] == value for name, value in local.items())
            and {path.relative_to(ROOT).as_posix() for path in observer_inputs(registry, suite=suite)} <= local.keys()
            and source_identity(local) == index["source_sha256"]["candidate"],
            "Dirty source inputs changed")
    variants = dirty_variants(method)
    for variant in variants:
        repaired = variant == "baseline-repaired"
        commit, original, _, overlay = baseline_sources(registry, "fixed_dirty" if repaired else SCOPES[0],
                                                       cancellation_repair=repaired)
        cooked = {**original, **overlay}
        actual_source = index["source_sha256"][variant] if repaired else index["baseline_overlay_sha256"]
        require(commit == index["baseline_commit"] and source_identity(original) == index["source_sha256"]["baseline"]
                and source_identity(cooked) == actual_source
                and all(digest(work / variant / path) == value for path, value in cooked.items()),
                f"The dirty workload substituted the {variant} Git source, observer or cancellation patch")
    inputs = index["inputs"]
    sizes = {shape["points"] for shape in requested}
    require(inputs.keys() == {"peer", "validator", "workbooks"} and
            inputs["workbooks"] == {str(points): workbooks(work, points, prepare=False) for points in sizes},
            "The dirty workload workbook roster differs from the original coordinates")
    for name in ("peer", "validator"):
        verified_executable(inputs[name])
    products = index["products"]
    require(products.keys() == index["source_sha256"].keys() == {*variants, "candidate"},
            "The dirty workload omitted or added a build role")
    configurations = {}
    for role, refs in products.items():
        checkout, target = (ROOT, ROOT / "target") if role == "candidate" else (work / role, work / "baseline-target")
        features = () if role == "candidate" else (FROZEN_OBSERVATION_FEATURE,)
        configurations[role] = verify_build(work / f"{role}-build", checkout, target, features, IMAGES, refs)
    for variant in variants:
        compare_builds({"baseline": configurations[variant], "candidate": configurations["candidate"]}, registry)
    require(index["cargo_events_sha256"] == {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
            "The actual Cargo dirty-workload build events changed")
    observations = make_observations(work, index, registry, replay=True)
    if not retained:
        return summary(index, observations, registry)
    from performance.frozen_observations import replay_fixed

    fixed = replay_fixed(retained, registry)
    combined = [*observations, *fixed["observations"]]
    result = summary({**index, "shapes": all_shapes}, combined, registry)
    result["retained_fixed_sampling"] = fixed["sampling"]
    result["retained_fixed_products"] = {
        role: {name: part["sha256"] for name, part in refs.items()} for role, refs in fixed["products"].items()
    }
    return result


def paired_dirty(work, registry, peer, validator, *, selected=None, suite="foundation"):
    """Execute the approved sparse and fixed dirty performance scopes."""
    require(all(path.is_file() and os.access(path, os.X_OK) for path in (peer, validator)),
            "The change-only workloads need the independent Modbus peer and XML validator")
    approved_baseline_limits(registry, suite=suite)
    work.mkdir(exist_ok=True)
    required = observer_inputs(registry, suite=suite)
    sources = workspace_inputs(work / "source-before", required)
    approved = shapes(registry)
    requested = approved if selected is None else selected
    require(requested and all(shape in approved and type(shape["points"]) is int and type(shape["changed"]) is int
                              for shape in requested) and len({coordinate(shape) for shape in requested}) == len(requested),
            "Change-only measurements require the registered shapes")
    method = baseline_method(registry, requested, suite)
    variants = dirty_variants(method)
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True,
                                       timeout=15).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    profile = release_profile(ROOT)
    require(registry["host_profile"]["cargo_profile"] == "release" and all(
        profile.get(key.replace("_", "-")) == value
        for key, value in registry["host_profile"].items() if key != "cargo_profile"),
            "The dirty host differs from the registered Release profile")
    builds, configurations, origins, overlays = {}, {}, {}, {}
    additional = {"thingsboard": THINGSBOARD}
    for variant in variants:
        checkout = work / variant
        repaired = variant == "baseline-repaired"
        _, frozen, staged, _, _ = stage_baseline(checkout, registry, "fixed_dirty" if repaired else SCOPES[0],
                                                   cancellation_repair=repaired)
        require(release_profile(checkout) == profile and frozen["rust-toolchain.toml"] == sources["rust-toolchain.toml"],
                "The dirty workloads must share the Release profile and toolchain")
        overlays[variant] = source_identity(staged)
        origins[variant] = overlays[variant] if repaired else source_identity(frozen)
        builds[variant], configurations[variant] = build(
            work / f"{variant}-build", checkout, baseline_build_environment(work, environment),
            features=(FROZEN_OBSERVATION_FEATURE,), additional_images=additional)
    builds["candidate"], configurations["candidate"] = build(work / "candidate-build", ROOT, environment,
                                                            features=(), additional_images=additional)
    origins["candidate"] = source_identity(sources)
    for variant in variants:
        compare_builds({"baseline": configurations[variant], "candidate": configurations["candidate"]}, registry)
    sizes = sorted({shape["points"] for shape in requested})
    tables = {str(points): workbooks(work, points, prepare=True) for points in sizes}
    index = {
        "schema_version": 3 if method else 2, "suite": suite, "shapes": requested,
        "pairs": registry["comparison"]["minimum_pairs"], "baseline_commit": registry["baseline_reference"]["gateway_commit"],
        "baseline_overlay_sha256": overlays["baseline"], "inputs_sha256": sources, "source_sha256": origins,
        "inputs": {"peer": artifact(peer), "validator": artifact(validator), "workbooks": tables},
        "machine": platform.machine(), "compiler": toolchain(), "products": builds, "broker": MOSQUITTO,
        "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in builds},
    }
    if method:
        index["baseline_method"] = method
    with mosquitto(work / "mosquitto") as port:
        index["broker_port"] = port
        observed = make_observations(work, index, registry, replay=False)
    after = workspace_inputs(work / "source-after", required)
    require(sources == after, "Change-only performance inputs changed: " + ", ".join(
        path for path in sorted(sources.keys() | after.keys()) if sources.get(path) != after.get(path)))
    save(work.parent / RECEIPT, index)
    return summary(index, observed, registry)
