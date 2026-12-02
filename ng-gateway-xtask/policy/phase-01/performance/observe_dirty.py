"""Run sparse and fixed change workloads through both original dynamic Gateways."""

from datetime import datetime, timedelta
from fractions import Fraction
from hashlib import sha256
from math import isfinite
import os
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys

from build_receipt import source_identity, toolchain, workspace_inputs
from check import ROOT, digest, read_ledger, require
from execution import save
from frozen_product import verify_frozen_product
from performance.dirty import verify_dirty
from performance.mqtt_fanout import MAX_LANE_RECORDS, SCALED_LANE_RECORDS, SCALED_PENDING_PACKETS
from performance.observe_delivery import (
    MOSQUITTO, THINGSBOARD, compare_builds, mosquitto, observer_inputs as delivery_inputs, queue_windows,
    relay, relay_command,
)
from performance.observe_mapped_json import compare, execution_order, recipe_for
from performance.observe_zero_rules import (
    BENCHMARK, MODBUS_IMAGE, REGISTRY, ROUND_TIMEOUT_SECONDS, artifact, build, collect, read_run,
    release_profile, verify_build, workbook,
)
from performance.paired_receipt import OBSERVATION_FEATURE, inside, read_receipt, verified_reference
from performance.stage_observer import baseline_sources, stage_baseline

SCOPES = ("sparse_dirty", "fixed_dirty")
DIRECTORY = "change-only"
RECEIPT = "dirty-receipt.json"
FIXED_REUSE_ENV = "NG_GATEWAY_P01_CURRENT_FIXED_OBSERVATIONS"
OBSERVER = "ng-gateway-core/src/dirty_observation.rs"
RELAY_SHAPE = {"destinations": 1, "slow_ack_delay_ms": 0}
IMAGES = {"image": MODBUS_IMAGE, "thingsboard": THINGSBOARD}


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


def approved_baseline_limits(registry):
    """Apply the three explicitly approved limits to the original product only."""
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
    require(commit == read_ledger()["effective_scope"]["public_sdk_release"]["frozen_commit"],
            "The fixed-change approval is for another frozen product")
    verify_frozen_product(commit)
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


def paired_scope(shape, pairs, registry):
    """Read the ordinary matched pair and independent MQTT throughput metrics."""
    result = {**shape, **compare(pairs, registry["comparison"])}
    matched = [pair for pair in pairs if pair["thermal_match"]]
    confirmed = None
    if matched:
        rates = {role: median(Fraction(row["results"][role]["confirmed_dirty_points"],
                                      row["results"][role]["window_ns"]) for row in matched)
                 for role in ("baseline", "candidate")}
        confirmed = float(rates["candidate"] / rates["baseline"])
    result["confirmed_throughput_ratio"] = confirmed
    return result


def relay_shape(shape):
    limit = {"max_lane_records": SCALED_LANE_RECORDS} if shape["changed"] == 100 else {}
    return {**RELAY_SHAPE, **limit, "max_pending_packets": SCALED_PENDING_PACKETS}


def observer_inputs(registry):
    return delivery_inputs(registry) | {
        Path(__file__).resolve(), REGISTRY, BENCHMARK, BENCHMARK.with_name("dirty.py"),
        *(ROOT / registry["baseline_reference"]["observer_sources"][scope] for scope in SCOPES),
    }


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
    products, inputs = index["products"][role], index["inputs"]
    return {
        "source_sha256": index["source_sha256"][role], "host": products["host"], "image": products["image"],
        "points": shape["points"], **recipe, "align_peer_start": True, "runtime_storage_bytes": 512 * 1024 * 1024,
        "peer": inputs["peer"], "validator": inputs["validator"], "channels": inputs["workbooks"][str(shape["points"])],
        "dirty": {**shape, "image": products["thingsboard"], "ports": relay_ready["ports"],
                  "client_prefix": "p01" + sha256(str(work).encode()).hexdigest()[:16], "acks": str(work / "broker")},
    }


def read_round(work, index, role, shape, recipe, *, measured=None):
    """Match the original terminal and the independently retired broker relay."""
    port = index["broker_port"]
    mqtt = read_receipt(work / "relay-ready.json")
    terminal = read_receipt(work / "relay-terminal.json")
    observer = relay_shape(shape)
    require(terminal == {"argv": relay_command(work / "broker", port, observer),
                         "pid": mqtt["pid"], "exit_code": 0}
            and mqtt["broker_port"] == port and mqtt["slow_ack_delay_ms"] == 0 and len(mqtt["ports"]) == 1
            and mqtt["max_lane_records"] == observer.get("max_lane_records", MAX_LANE_RECORDS)
            and mqtt["max_pending_packets"] == observer["max_pending_packets"]
            and type(mqtt["ports"][0]) is int and 0 < mqtt["ports"][0] < 65536,
            "The original independent change-only relay did not retire normally")
    if measured is None:
        plan = plan_for(work, index, role, shape, recipe, mqtt)
        measured = read_run(work, role, plan, recipe["observation"])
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
    queue = read_receipt(output / "delivery-queues.json")
    apps = [row["id"] for row in queue["apps"]]
    require(len(apps) == 1, "The dirty workload needs one original application owner")
    physical = work / "broker/lane-0.jsonl"
    facts = verify_dirty(output, physical, report, shape, recipe["observation"], measured["ingress"],
                         read_receipt(output / "dirty-points.json"))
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


def make_observations(work, index, registry, *, replay):
    """Observe every registered size independently and keep scheduled red pairs."""
    recipe = recipe_for(registry)
    limits = approved_baseline_limits(registry)
    measurements, traces = [], set()
    previous_end = None
    for shape in index["shapes"]:
        limit = limits.get((shape["points"], shape["changed"])) if shape["scope"] == "fixed_dirty" else None
        pairs = []
        for pair in range(1, index["pairs"] + 1):
            order, results = ["candidate"] if limit else execution_order(pair), {}
            for role in order:
                folder = work / f"{coordinate(shape)}-{pair}-{role}"
                try:
                    if replay:
                        folder = inside(folder)
                        terminal = read_receipt(folder / f"{role}-terminal.json")
                        start = datetime.fromisoformat(terminal["at_utc"])
                        elapsed = terminal["elapsed_seconds"]
                        require(elapsed > 0 and (previous_end is None or start >= previous_end),
                                "The dirty measurements changed the registered non-overlapping order")
                        previous_end = start + timedelta(seconds=elapsed)
                        actual = read_round(folder, index, role, shape, recipe)
                    else:
                        actual = observe_round(folder, index, role, shape, recipe)
                    for key in ("dirty_sha256", "broker_sha256", "ingress_sha256"):
                        require(actual[key] not in traces, f"Reused original dirty observation: {key}")
                        traces.add(actual[key])
                except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                    if replay:
                        raise
                    actual = {"state": "FAILED", "detail": str(error).replace(str(work) + "/", "")}
                results[role] = actual
                if not replay:
                    label = "round" if limit else "pair"
                    print(f"{coordinate(shape)} {label} {pair} {role} {actual['state']} {actual.get('detail', '')}",
                          file=sys.stderr, flush=True)
            pairs.append({"round" if limit else "pair": pair, "order": order, "results": results})
            if any(result["state"] != "PASSED" for result in results.values()):
                break
        if limit:
            measurements.append(candidate_scope(shape, limit, pairs, registry["comparison"]["minimum_pairs"]))
            continue
        measurements.append(paired_scope(shape, pairs, registry))
        if not replay and shape == index["shapes"][0] and len(pairs) == 1 and any(
            side["state"] != "PASSED" for side in pairs[-1]["results"].values()
        ):
            break
    return measurements


def complete_observation(row, count):
    rounds = row["candidate_rounds"] if row.get("baseline_status") == "limited" else row["pairs"]
    return (row["complete"] and len(rounds) == count
            and all(outcome["state"] == "PASSED" for sample in rounds for outcome in sample["results"].values()))


def summary(index, observations, registry):
    return {
        "phase": "P01", "scope": list(SCOPES), "profile": registry["host_profile"],
        "source_sha256": index["source_sha256"]["candidate"], "baseline_commit": index["baseline_commit"],
        "baseline_source_sha256": index["source_sha256"]["baseline"], "compiler": index["compiler"],
        "baseline_overlay_sha256": index["baseline_overlay_sha256"], "machine": index["machine"],
        "cargo_events_sha256": index["cargo_events_sha256"], "observations": observations,
        "products": {role: {name: part["sha256"] for name, part in refs.items()}
                     for role, refs in index["products"].items()},
        "complete": (index["shapes"] == shapes(registry) and len(observations) == len(index["shapes"])
                     and all(complete_observation(row, index["pairs"]) for row in observations)),
    }


def verify_dirty_pairs(receipt, registry, sources):
    """Recompute all registered dirty coordinates on the same frozen host and image pairs."""
    work = inside(receipt.parent / DIRECTORY)
    index = read_receipt(receipt)
    all_shapes = shapes(registry)
    retained = index.get("retained_fixed")
    requested = [shape for shape in all_shapes if shape["scope"] == "sparse_dirty"] if retained else all_shapes
    require(index["schema_version"] == 1 and index["shapes"] == requested and index["broker"] == MOSQUITTO
            and type(index["pairs"]) is int and index["pairs"] >= registry["comparison"]["minimum_pairs"]
            and index["machine"] == platform.machine() and index["compiler"] == toolchain()
            and 0 < index["broker_port"] < 65536, "Dirty observations lack the registered matrix or toolchain")
    local = index["inputs_sha256"]
    require(set(local) <= sources.keys() and all(sources[name] == value for name, value in local.items())
            and {path.relative_to(ROOT).as_posix() for path in observer_inputs(registry)} <= local.keys()
            and source_identity(local) == index["source_sha256"]["candidate"],
            "Dirty source inputs changed")
    commit, original, _, overlay = baseline_sources(registry, SCOPES[0])
    cooked = {**original, **overlay}
    require(commit == index["baseline_commit"] and source_identity(original) == index["source_sha256"]["baseline"]
            and source_identity(cooked) == index["baseline_overlay_sha256"] and cooked[OBSERVER] == local[OBSERVER]
            and all(digest(work / "baseline" / path) == value for path, value in cooked.items()),
            "The dirty workloads used a different Git baseline or observer")
    inputs = index["inputs"]
    sizes = {shape["points"] for shape in requested}
    require(inputs.keys() == {"peer", "validator", "workbooks"} and
            inputs["workbooks"] == {str(points): workbooks(work, points, prepare=False) for points in sizes},
            "The dirty workload workbook roster differs from the original coordinates")
    for name in ("peer", "validator"):
        verified_reference(inputs[name])
    products = index["products"]
    require(products.keys() == {"baseline", "candidate"}, "The dirty workload omitted an original build role")
    configurations = {}
    for role, refs in products.items():
        checkout, target = (work / "baseline", work / "baseline-target") if role == "baseline" else (ROOT, ROOT / "target")
        configurations[role] = verify_build(work / f"{role}-build", checkout, target, (OBSERVATION_FEATURE,), IMAGES, refs)
    compare_builds(configurations, registry)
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


def paired_dirty(work, registry, peer, validator, *, selected=None):
    """Execute the approved sparse and fixed dirty performance scopes."""
    require(all(path.is_file() and os.access(path, os.X_OK) for path in (peer, validator)),
            "The change-only workloads need the independent Modbus peer and XML validator")
    work.mkdir(exist_ok=True)
    required = observer_inputs(registry)
    sources = workspace_inputs(work / "source-before", required)
    checkout = work / "baseline"
    base, frozen, staged, _, _ = stage_baseline(checkout, registry, SCOPES[0])
    profile = release_profile(ROOT)
    require(registry["host_profile"]["cargo_profile"] == "release" and release_profile(checkout) == profile
            and all(profile.get(key.replace("_", "-")) == value for key, value in registry["host_profile"].items()
                    if key != "cargo_profile")
            and staged[OBSERVER] == sources[OBSERVER]
            and frozen["rust-toolchain.toml"] == sources["rust-toolchain.toml"],
            "The dirty workloads must share the approved Release profile, compiler and observer")
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True,
                                       timeout=15).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    additional = {"thingsboard": THINGSBOARD}
    baseline, original = build(work / "baseline-build", checkout,
                               {**environment, "CARGO_TARGET_DIR": str(work / "baseline-target")},
                               additional_images=additional)
    candidate, current = build(work / "candidate-build", ROOT, environment, additional_images=additional)
    compare_builds({"baseline": original, "candidate": current}, registry)
    approved = shapes(registry)
    requested = approved if selected is None else selected
    require(requested and all(shape in approved for shape in requested)
            and len({coordinate(shape) for shape in requested}) == len(requested),
            "Change-only measurements require the registered shapes")
    sizes = sorted({shape["points"] for shape in requested})
    tables = {str(points): workbooks(work, points, prepare=True) for points in sizes}
    products = {"baseline": baseline, "candidate": candidate}
    index = {
        "schema_version": 1, "shapes": requested, "pairs": registry["comparison"]["minimum_pairs"], **base,
        "baseline_overlay_sha256": source_identity(staged), "inputs_sha256": sources,
        "source_sha256": {"baseline": source_identity(frozen), "candidate": source_identity(sources)},
        "inputs": {"peer": artifact(peer), "validator": artifact(validator), "workbooks": tables},
        "machine": platform.machine(), "compiler": toolchain(), "products": products, "broker": MOSQUITTO,
        "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
    }
    with mosquitto(work / "mosquitto") as port:
        index["broker_port"] = port
        observed = make_observations(work, index, registry, replay=False)
    after = workspace_inputs(work / "source-after", required)
    require(sources == after, "Change-only performance inputs changed: " + ", ".join(
        path for path in sorted(sources.keys() | after.keys()) if sources.get(path) != after.get(path)))
    save(work.parent / RECEIPT, index)
    return summary(index, observed, registry)
