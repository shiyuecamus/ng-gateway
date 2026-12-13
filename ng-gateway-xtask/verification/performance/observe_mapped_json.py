#!/usr/bin/env python3.13
"""Observe the registered native mapped Kafka path with the original independent peers."""

import argparse
from fractions import Fraction
from itertools import accumulate
import json
import os
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_receipt import input_paths, source_identity, toolchain, workspace_inputs
from check import ROOT, SHA256, digest, require
from execution import execute, ordered_measurement_end, save
from performance.kafka_peer import IMAGE, kafka_peer, read_topic, topics
from performance.mapped_delivery import MappedDelivery
from performance.mapped_json import ROUTES, mapped_round
from performance.observe_zero_rules import (
    BENCHMARK_INPUTS,
    BENCHMARK, MODBUS_IMAGE, REGISTRY, artifact, baseline_build_environment, build, installed_role, release_profile,
    selection_contract, verify_build, workbook,
)
from performance.paired_receipt import inside, read_receipt, verified_executable, verified_reference
from performance.stage_observer import baseline_sources, stage_baseline

SCOPE = "mapped_json"
WORK_DIRECTORY = "mapped-json"
RECEIPT = "mapped-json-receipt.json"
IMAGE_SPEC = ("ng-plugin-kafka", "ng-gateway-northward/kafka", "ng_plugin_kafka")
ROUND_TIMEOUT_SECONDS = 220
FILES = (
    "mapping-codec.tsv", "mapping-allocations.tsv", "mapping-revisions.json",
    "mapping-drain.json", "mapping-fences.json",
    "process-resources.json", "resident-owners.json", "report.json", "process-retirement.json",
    "sqlite-readback.json", "gateway.toml", "channel-1-peer.jsonl",
)


def round_plan(role, products, inputs, mapping, broker, topic):
    return {
        "role": role, "period_ms": mapping["period_ms"], "points": mapping["points"],
        **selection_contract(inputs),
        "source_sha256": inputs["source_sha256"], "align_peer_start": True,
        "runtime_storage_bytes": 512 * 1024 * 1024,
        "host": products["host"], "image": products["image"],
        "mapping": {"image": products["kafka"], "topic": topic, "broker": broker["endpoint"],
                    "broker_container": broker["container"],
                    **mapping["observation"]},
        "peer": inputs["peer"], "validator": inputs["validator"], "channels": [inputs["channel"]],
    }


def run_round(directory, role, products, inputs, mapping, peers):
    """Run the registered production roles and read back the independent Kafka partitions."""
    directory.mkdir()
    owner, endpoint, image = peers
    broker = {"container": owner, "endpoint": endpoint, "image_sha256": image}
    topic = "foundation-mapped-" + uuid4().hex
    plan = directory / "schedule.json"
    data = round_plan(role, products, inputs, mapping, broker, topic)
    save(plan, data)
    output = directory / "output"
    topics(owner, topic, "create")
    try:
        terminal = execute(["node", str(BENCHMARK), str(plan), str(output)], directory, ROOT / "target",
                           ROUND_TIMEOUT_SECONDS, separate_stderr=True,
                           environment={**os.environ, "TMPDIR": str(directory)})
        save(directory / "terminal.json", terminal)
        if terminal["state"] != "PASSED":
            diagnostic = Path(terminal["stderr"]["path"]).read_text(errors="replace").splitlines()[-12:]
            details = "\n".join(diagnostic)
            print(details, file=sys.stderr)
            return {"state": terminal["state"], "exit_code": terminal["exit_code"], "detail": details}
        observed = {route: output / f"broker-{route}.jsonl" for route in ROUTES}
        for route, trace in observed.items():
            read_topic(owner, topic + "-" + route, trace)
        return read_round(directory, role, products, inputs, mapping, broker)
    finally:
        topics(owner, topic, "delete")


def physical_coverage(path, points, publications):
    """Recompute the amount of complete Modbus register coverage from the independent requests."""
    require(path.stat().st_size < 16 * 1024 * 1024, "Oversized independent Modbus trace")
    registers = [0] * (points + 1)
    peer_reads = 0
    final = None
    with path.open() as stream:
        startup = json.loads(stream.readline())
        for line in stream:
            final = json.loads(line)
            if "function" not in final:
                continue
            peer_reads += 1
            address, count = final["address"], final["quantityOrValue"]
            require(final["function"] == 3 and final["reads"] == peer_reads
                    and type(address) is int and type(count) is int and 0 < count <= 125
                    and 0 <= address < address + count <= points and final.get("unit", 1) == 1,
                    "The independent Modbus frame sequence changed its holding-register range")
            registers[address] += 1
            registers[address + count] -= 1
    scans = min(accumulate(registers[:-1]))
    require(startup["mode"] == "tcp" and startup["library"] == "3.2.0"
            and final is not None and final["active"] == 0 and final["writes"] == 0
            and final["reads"] == peer_reads and scans >= publications,
            f"Independent Modbus coverage has {scans} complete scans for {publications} physical observations")
    return {"reads": peer_reads, "complete_scans": scans, "physical_observations": publications}


def verify_last_scans(path, cuts, points, readings, samples):
    """Verify both live route cutoffs against the independent physical peer and Kafka bytes."""
    require(isinstance(cuts, dict) and cuts.keys() == set(ROUTES), "Missing one of the two physical input cutoffs")
    last_read = 0
    for route in ROUTES:
        cut = cuts[route]
        require(cut.keys() == {"first_read", "last_read", "first_request_ms", "next_scan_ms",
                               "confirmed_timestamp_ms", "acknowledged_operations"}
                and all(type(cut[field]) is int and cut[field] > 0 for field in
                        ("first_read", "last_read", "first_request_ms", "next_scan_ms", "confirmed_timestamp_ms"))
                and last_read < cut["first_read"] <= cut["last_read"]
                and cut["first_request_ms"] <= cut["confirmed_timestamp_ms"] <= cut["next_scan_ms"]
                and isinstance(cut["acknowledged_operations"], str) and cut["acknowledged_operations"].isdigit()
                and int(cut["acknowledged_operations"]) > 0, f"Invalid physical cutoff on Kafka route {route}")
        last_read = cut["last_read"]
        confirmed = [r for r in samples["observed_revisions"][route]
                     if r["physical_observation"] and r["timestamp_ms"] == cut["confirmed_timestamp_ms"]]
        require(sum(r["points"] for r in confirmed) == points, f"Kafka route {route} lacks its complete terminal input")
        if coverage := samples.get("delivery_coverage"):
            require(coverage["routes"][route]["final_source_timestamp_ms"] == cut["confirmed_timestamp_ms"],
                    f"Kafka route {route} acknowledged an earlier publication before retiring its source")
    require(last_read == readings, "The peer served another physical read after the final input fence")
    next_register = dict.fromkeys(ROUTES, 0)
    with path.open("rb") as peer:
        for line in peer:
            row = json.loads(line)
            if row.get("function") != 3:
                continue
            for route, cut in cuts.items():
                if cut["first_read"] <= row["reads"] <= cut["last_read"]:
                    require(row["address"] == next_register[route], f"Independent route {route} final scan has a hole")
                    next_register[route] += row["quantityOrValue"]
    require(all(count == points for count in next_register.values()), "Final physical scan is missing registers")
    return cuts


def read_round(directory, role, products, inputs, mapping, broker):
    """Recompute one real round from its terminal, source plan and original output."""
    output = directory / "output"
    plan = directory / "schedule.json"
    terminal = read_receipt(directory / "terminal.json")
    require(terminal["state"] == "PASSED" and type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and terminal["argv"] == ["node", str(BENCHMARK), str(plan), str(output)]
            and terminal["cwd"] == str(ROOT) and terminal["target"] == str(ROOT / "target")
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit")),
            "Mapped JSON needs this round's successful actual Gateway terminal")
    for stream in ("log", "stderr"):
        verified_reference(terminal[stream])
    data = read_receipt(plan)
    topic = data["mapping"]["topic"]
    require(data == round_plan(role, products, inputs, mapping, broker, topic),
            "Mapping scheduled inputs differ from this run's declared build and physical workload")
    observed = {route: output / f"broker-{route}.jsonl" for route in ROUTES}
    image = broker["image_sha256"]
    revision = read_receipt(output / "mapping-revisions.json")
    before, after = revision["revisions"]
    require(all(item["configurationState"] == "active" and item["desiredRevision"] == item["appliedRevision"]
                for item in (before, after))
            and int(after["desiredRevision"]) == int(before["desiredRevision"]) + 1,
            "The installed Kafka application did not apply the exact next durable revision")
    report = read_receipt(output / "report.json")
    require(report["state"] == "PASSED" and report["scope"] == SCOPE + "_observation"
            and report["source_sha256"] == inputs["source_sha256"] and report["role"] == role
            and report["points"] == mapping["points"] and report["artifacts"] ==
            [data[key] for key in ("host", "image", "peer", "validator")] +
            data["channels"] + [data["mapping"]["image"]],
            "The measured Gateway did not run with the selected Cargo and physical inputs")
    retirement = read_receipt(output / "process-retirement.json")
    retired, = retirement["peers"]
    require(retirement["gateway"] == {"code": 0, "signal": None}
            and retired["signal"] == "SIGTERM" and retired["drain"] is True,
            "The measured Gateway or the physical peer did not retire normally")
    sqlite, = read_receipt(output / "sqlite-readback.json")
    channel, = report["channels"]
    require(sqlite == {"channel_id": channel["id"], "points": mapping["points"], "devices": 1},
            "The installed durable topology differs from the selected mapping scale")
    timing, allocation = (output / name for name in FILES[:2])
    require(digest(timing) == report["codec_sha256"] and digest(allocation) == report["allocation_sha256"],
            "Mapped JSON raw observations changed after the actor ran")
    peer_trace = output / "channel-1-peer.jsonl"
    physical = physical_coverage(peer_trace, mapping["points"], 0)
    lineage = None
    if role == "candidate":
        path = output / "mapping-delivery.tsv"
        require(digest(path) == report["delivery_sha256"], "Mapped source or destination witness changed")
        lineage = MappedDelivery(path, mapping["points"])
    samples = mapped_round(timing, allocation, observed, mapping["points"], revision["pid"], revision["app"],
                           complete_peer_scans=physical["complete_scans"], lineage=lineage)
    fences = output / "mapping-fences.json"
    require(digest(fences) == report["field_fences_sha256"], "The original mapped field cutoffs changed")
    cuts = verify_last_scans(peer_trace, read_receipt(fences), mapping["points"], physical["reads"], samples)
    actual_counts = {route: len(rows) for route, rows in samples["observed_revisions"].items()}
    require(read_receipt(output / "mapping-drain.json") == {"beforeSwitch": actual_counts["a"], "final": actual_counts},
            "Independent Kafka offsets and the final mapped trace disagree after the input drained")
    resources = read_receipt(output / "process-resources.json")
    start, end = (resources[name] for name in ("start", "end"))
    require(int(start["monotonic_ns"]) < int(end["monotonic_ns"])
            and 0 <= start["cpu_time_ns"] <= end["cpu_time_ns"]
            and all(type(row[key]) is int and row[key] > 0 for row in (start, end)
                    for key in ("rss_bytes", "threads", "open_file_descriptors")),
            "Mapping lacks usable observations from its actual Gateway process")
    resident = read_receipt(output / "resident-owners.json")
    require(all(int(row["native"]["images"]["used"]) >= 2 and int(row["native"]["bytes"]["used"]) > 0
                and int(row["retained"]["retained"]["used"]) >= 0 for row in resident.values()),
            "The measured workload lost a native image owner or retained budget")
    accepted_physical = (sum(row["physical_publications"] for row in samples["delivery_coverage"]["routes"].values())
                         if lineage is not None else sum(samples["physical_records"].values()) + samples["newer_retained_observations"])
    require(physical["complete_scans"] >= accepted_physical,
            "Independent Modbus coverage is short of the actual physical and retained observations")
    physical["physical_observations"] = accepted_physical
    observers = {name: digest(output / name) for name in FILES}
    observers.update((path.name, digest(path)) for path in observed.values())
    if lineage is not None:
        observers["mapping-delivery.tsv"] = report["delivery_sha256"]
    return {"state": "PASSED", "exit_code": 0, "source_sha256": inputs["source_sha256"],
            "broker_image": image, "resources": resources, "revisions": revision["revisions"],
             "observations_sha256": observers, "physical_coverage": physical, "input_fences": cuts, **samples}


def compare(pairs, comparison):
    """Compare only matched interleaved windows, retaining scheduled failures."""
    matched = []
    for pair in pairs:
        results = pair["results"].values()
        temperatures = [side["thermal_state"] for row in results if row["state"] == "PASSED"
                        for side in row["resources"].values()]
        pair["thermal_match"] = len(temperatures) == 4 and all(temperatures) and len(set(temperatures)) == 1
        if pair["thermal_match"]:
            matched.append(pair)
    ratio = None
    if matched:
        rates = {role: median(Fraction(item["results"][role]["accepted_points"],
                                      item["results"][role]["window_ns"]) for item in matched)
                 for role in ("baseline", "candidate")}
        ratio = rates["candidate"] / rates["baseline"]
    meets = ratio is not None and ratio * 100 >= comparison["throughput_retained_percent_minimum"]
    return {"pairs": pairs, "thermally_matched_pairs": len(matched),
            "throughput_ratio": float(ratio) if ratio is not None else None,
            "meets_minimum_throughput": meets,
            "complete": meets and len(matched) >= comparison["minimum_pairs"]}


def observer_inputs(registry):
    """Bind the workload scripts and the original observer patch."""
    return input_paths() | {
        REGISTRY, Path(__file__).resolve(), *BENCHMARK_INPUTS,
        *(BENCHMARK.with_name(name) for name in ("mapped_json.py", "mapped_delivery.py", "kafka_peer.py",
                                                "stage_observer.py", "observe_zero_rules.py", "ingress.py")),
        Path(__file__).with_name("stage_observer.py"),
    }


def recipe_for(registry):
    return {
        "period_ms": registry["workloads"]["zero_rules"]["baseline_topology"]["period_ms"],
        "observation": {key: registry["observation"][key] for key in ("warmup_seconds", "measurement_seconds")},
    }


def execution_order(number):
    return ["baseline", "candidate"] if number % 2 else ["candidate", "baseline"]


def observed_build(work, role, products):
    """Verify that the measured copies came from the named role's actual Cargo build."""
    checkout, target = (ROOT, ROOT / "target") if role == "candidate" else (
        work / "baseline", work / "baseline-target",
    )
    return verify_build(work / f"{role}-build", checkout, target, (),
                        {"image": MODBUS_IMAGE, "kafka": IMAGE_SPEC}, products)


def check_build_configurations(configurations):
    """Both roles must use the approved Release and only the registered observation feature."""
    require(all(configurations["baseline"][part]["profile"] == configurations["candidate"][part]["profile"]
                for part in configurations["baseline"])
            and all(not value["features"] for config in configurations.values() for value in config.values()),
            "Mapped JSON roles used a different profile or unregistered measurement feature")


def summarize(index, observations, registry):
    """Derive the comparison from the recorded measurements and inputs."""
    return {
        "suite": "foundation", "scope": SCOPE, "profile": registry["host_profile"], "scales": observations,
        "source_sha256": index["source_sha256"]["candidate"], "baseline_commit": index["baseline_commit"],
        "baseline_source_sha256": index["source_sha256"]["baseline"],
        "baseline_overlay_sha256": index["baseline_overlay_sha256"],
        "inputs": index["inputs"], "broker": IMAGE, "machine": index["machine"], "compiler": index["compiler"],
        "products": {role: {name: item["sha256"] for name, item in data.items()}
                     for role, data in index["products"].items()},
        "cargo_events_sha256": index["cargo_events_sha256"],
        "complete": ([row["points"] for row in observations] == registry["workloads"][SCOPE]["points"]
                     and all(row["complete"] and len(row["pairs"]) == index["pairs"]
                             and all(result["state"] == "PASSED" for pair in row["pairs"]
                                     for result in pair["results"].values()) for row in observations)),
    }


def verify_mapping(receipt, registry, sources):
    """Replay every required pair from its actual native trace and independent broker payload."""
    index = read_receipt(receipt)
    work = inside(receipt.parent / WORK_DIRECTORY)
    approved = registry["workloads"][SCOPE]["points"]
    comparison = registry["comparison"]
    require(index["schema_version"] == 2 and index["scope"] == SCOPE and index["scales"] == approved
            and type(index["pairs"]) is int and index["pairs"] >= comparison["minimum_pairs"]
            and index["compiler"] == toolchain() and index["machine"] == platform.machine(),
            "Mapped JSON receipt lacks the required scales, pairs or actual execution inputs")
    local = index["inputs_sha256"]
    require(set(local) <= sources.keys() and all(sha == sources[name] for name, sha in local.items())
            and {path.relative_to(ROOT).as_posix() for path in observer_inputs(registry)} <= local.keys()
            and source_identity(local) == index["source_sha256"]["candidate"],
            "Mapped JSON measurements belong to different source inputs")
    commit, original, _, overlay = baseline_sources(registry, SCOPE)
    prepared = {**original, **overlay}
    require(index["baseline_commit"] == commit and source_identity(original) == index["source_sha256"]["baseline"]
            and source_identity(prepared) == index["baseline_overlay_sha256"]
            and all(digest(work / "baseline" / path) == sha for path, sha in prepared.items()),
            "Mapped JSON baseline differs from its original Git and observer inputs")
    broker = index["broker"]
    require(broker["reference"] == IMAGE and broker["endpoint"].startswith("127.0.0.1:")
            and SHA256.fullmatch(broker["container"])
            and broker["image_sha256"].startswith("sha256:")
            and SHA256.fullmatch(broker["image_sha256"].removeprefix("sha256:")),
            "Mapped JSON needs the actual pinned loopback broker")
    inputs = index["inputs"]
    require(set(inputs) == {"peer", "validator"}, "Mapped JSON independent input roles changed")
    for ref in inputs.values():
        verified_executable(ref)
    products = index["products"]
    require(set(products) == {"baseline", "candidate"}, "Mapped JSON build roles changed")
    check_build_configurations({role: observed_build(work, role, products[role]) for role in products})
    require(index["cargo_events_sha256"] == {role: digest(work / f"{role}-build" / "cargo.jsonl")
                                                for role in products}, "Mapped JSON Cargo events changed")
    observations, topics_seen = [], set()
    previous_end = None
    recipe = recipe_for(registry)
    for points in approved:
        reference = index["workbooks"][str(points)]
        require(verified_reference(reference) == work / f"channel-{points}.xlsx", "Mapped JSON workbook changed")
        channel = {"channel": 1, "point_rows": points, **reference}
        pairs = []
        for number in range(1, index["pairs"] + 1):
            order = execution_order(number)
            results = {}
            for role in order:
                directory = inside(work / f"{points}-{number}-{role}")
                terminal = read_receipt(directory / "terminal.json")
                previous_end = ordered_measurement_end(terminal, previous_end)
                topic = read_receipt(directory / "schedule.json")["mapping"]["topic"]
                require(topic not in topics_seen, "Mapped JSON comparison reused a broker topic")
                topics_seen.add(topic)
                result_inputs = {**inputs, "source_sha256": index["source_sha256"][role], "channel": channel, **installed_role(role)}
                results[role] = read_round(directory, role, products[role], result_inputs,
                                           {**recipe, "points": points}, broker)
            pairs.append({"pair": number, "order": order, "results": results})
        observations.append({"points": points, **compare(pairs, comparison)})
    return summarize(index, observations, registry)


def paired_mapping(work, registry, peer, validator, scales=None, pairs=None):
    """Build once per source and alternate the same physical workloads."""
    work.mkdir()
    require(all(path.is_file() and os.access(path, os.X_OK) for path in (peer, validator)),
            "The mapped JSON workload requires the independent Modbus peer and XML validator")
    approved_scales = registry["workloads"][SCOPE]["points"]
    selected_scales = approved_scales if scales is None else scales
    comparison = registry["comparison"]
    count = comparison["minimum_pairs"] if pairs is None else pairs
    require(selected_scales and len(selected_scales) == len(set(selected_scales))
            and set(selected_scales) <= set(approved_scales) and count > 0,
            "Mapped JSON coordinates differ from the approved workload")
    required = observer_inputs(registry)
    sources = workspace_inputs(work / "source-before", required)
    checkout = work / "baseline"
    base, frozen, staged, _, _ = stage_baseline(checkout, registry, scope=SCOPE)
    configured = registry["host_profile"]
    profile = release_profile(ROOT)
    require(configured["cargo_profile"] == "release" and release_profile(checkout) == profile
            and all(profile.get(key.replace("_", "-")) == value for key, value in configured.items()
                    if key != "cargo_profile")
            and digest(checkout / "rust-toolchain.toml") == sources["rust-toolchain.toml"],
            "Mapped JSON builds must share the approved Release profile and compiler")
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True,
                                       timeout=15).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    baseline_environment = baseline_build_environment(work, environment)
    images = {"kafka": IMAGE_SPEC}
    roles = {
        "baseline": build(work / "baseline-build", checkout, baseline_environment, features=(), additional_images=images),
        "candidate": build(work / "candidate-build", ROOT, environment, features=(), additional_images=images),
    }
    check_build_configurations({role: value[1] for role, value in roles.items()})
    recipe = recipe_for(registry)
    origin = {"baseline": source_identity(frozen), "candidate": source_identity(sources)}
    inputs = {"peer": artifact(peer), "validator": artifact(validator)}
    observations, workbooks = [], {}
    with kafka_peer() as broker:
        for points in selected_scales:
            channel = work / f"channel-{points}.xlsx"
            workbook(channel, 1, points)
            workbooks[str(points)] = artifact(channel)
            channel_input = {"channel": 1, "point_rows": points, **workbooks[str(points)]}
            rows = []
            for number in range(1, count + 1):
                order = execution_order(number)
                results = {}
                for role in order:
                    directory = work / f"{points}-{number}-{role}"
                    try:
                        results[role] = run_round(directory, role, roles[role][0],
                                                  {**inputs, "source_sha256": origin[role], "channel": channel_input, **installed_role(role)},
                                                  {**recipe, "points": points}, broker)
                    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                        results[role] = {"state": "FAILED", "detail": str(error).replace(str(work) + "/", "")}
                    result = results[role]
                    print(f"Mapped JSON {points} points pair {number} {role} {result['state']}"
                          f" {result.get('detail', '')}", file=sys.stderr, flush=True)
                rows.append({"pair": number, "order": order, "results": results})
                if any(result["state"] != "PASSED" for result in results.values()):
                    break
            observations.append({"points": points, **compare(rows, comparison)})
            if len(rows) != count or any(result["state"] != "PASSED" for result in rows[-1]["results"].values()):
                break
    require(sources == workspace_inputs(work / "source-after", required),
            "The primary workspace changed during mapped JSON measurement")
    index = {
        "schema_version": 2, "scope": SCOPE, "scales": selected_scales, "pairs": count,
        "source_sha256": origin, "inputs_sha256": sources, **base,
        "baseline_overlay_sha256": source_identity(staged), "inputs": inputs,
        "broker": {"reference": IMAGE, "container": broker[0], "endpoint": broker[1], "image_sha256": broker[2]},
        "machine": platform.machine(), "compiler": toolchain(), "workbooks": workbooks,
        "products": {role: data[0] for role, data in roles.items()},
        "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in roles},
    }
    save(work.parent / RECEIPT, index)
    return summarize(index, observations, registry)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--modbus-peer", type=Path, required=True)
    parser.add_argument("--validator", type=Path, required=True)
    parser.add_argument("--points", type=int, action="append")
    parser.add_argument("--pairs", type=int, help="rehearse fewer rounds without qualifying the workload")
    args = parser.parse_args()
    try:
        registry = read_receipt(REGISTRY)
        with TemporaryDirectory(prefix="foundation-mapped-json-", dir=ROOT / "target") as directory:
            directory = Path(directory)
            result = paired_mapping(directory / WORK_DIRECTORY, registry,
                                    args.modbus_peer.resolve(strict=True), args.validator.resolve(strict=True),
                                    args.points, args.pairs)
            if result["complete"]:
                current = workspace_inputs(directory / "current-source", observer_inputs(registry))
                require(result == verify_mapping(directory / RECEIPT, registry, current),
                        "Mapped JSON report differs from its independently replayed input")
            print(json.dumps(result, sort_keys=True))
            return 0 if result["complete"] else 1
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Mapped JSON observation failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
