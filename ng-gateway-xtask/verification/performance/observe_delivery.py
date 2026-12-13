#!/usr/bin/env python3.13
"""Compare the registered fan-out and delayed-PUBACK shapes in both Release Gateways."""

import argparse
from contextlib import contextmanager
from fractions import Fraction
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
import select
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_receipt import PROTOCOL_TESTS, input_paths, source_identity, toolchain, workspace_inputs
from check import ROOT, digest, require
from execution import execute, ordered_measurement_end, save
from performance.delivery import METER, REGISTER, actor_attempts, delivery_rows, independent_receipts, physical_stimuli
from performance.ingress import ingress_samples
from performance.observe_mapped_json import compare, execution_order, recipe_for
from performance.observe_zero_rules import (
    BENCHMARK_INPUTS,
    BENCHMARK, MODBUS_IMAGE, REGISTRY, artifact, baseline_build_environment, build, installed_role, release_profile,
    selection_contract, verify_build, workbook,
)
from performance.paired_receipt import FROZEN_OBSERVATION_FEATURE, inside, read_receipt, verified_executable, verified_reference
from performance.stage_observer import baseline_sources, stage_baseline

# Keep repository policy modules ahead of same-named test programs.
sys.path.append(str(PROTOCOL_TESTS))
from native_protocol_fixtures import MOSQUITTO, mosquitto

SCOPES = ("fan_out", "slow_sink")
WORK_DIRECTORY = "delivery"
RECEIPT = "delivery-receipt.json"
ROUND_TIMEOUT_SECONDS = 210
RELAY = Path(__file__).resolve().with_name("mqtt_fanout.py")
THINGSBOARD = ("ng-plugin-thingsboard", "ng-gateway-northward/thingsboard", "ng_plugin_thingsboard")


def shapes(registry):
    """Read the only registered live broker coordinates."""
    contract = registry["workloads"]
    return [{"scope": "fan_out", "destinations": count, "slow_ack_delay_ms": 0}
            for count in contract["fan_out"]["destinations"]] + [
        {"scope": "slow_sink", "destinations": 2, "slow_ack_delay_ms": contract["slow_sink"]["slow_ack_delay_ms"]},
    ]


def identity(shape):
    return f"{shape['scope']}-{shape['destinations']}"


def observer_inputs(registry):
    """Bind test admission, physical peer source, independent broker and original observer placement."""
    return input_paths() | {
        Path(__file__).resolve(), RELAY, REGISTRY, *BENCHMARK_INPUTS,
        *(BENCHMARK.with_name(name) for name in ("delivery.py", "stage_observer.py",
                                                "observe_zero_rules.py", "observe_mapped_json.py", "ingress.py")),
        *(PROTOCOL_TESTS / name for name in ("native_protocol_fixtures.py", "mqtt_ack_relay.py",
                                             "fixtures/peers/modbus_tcp.c")),
        Path(__file__).with_name("stage_observer.py"),
    }


def relay_command(output, broker_port, shape, *, runner=RELAY):
    command = [sys.executable, "-B", str(runner), "--broker-port", str(broker_port), "--output", str(output),
               "--lanes", str(shape["destinations"]), "--slow-ack-delay-ms", str(shape["slow_ack_delay_ms"])]
    for key in ("max_lane_records", "max_pending_packets"):
        if key in shape:
            command += ["--" + key.replace("_", "-"), str(shape[key])]
    return command


@contextmanager
def relay(directory, broker_port, shape):
    """Start and retire the original MQTT relay process, on its own ports."""
    output = directory / "broker"
    output.mkdir(mode=0o700)
    command = relay_command(output, broker_port, shape)
    with (directory / "relay.stderr").open("xb") as error, subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=error, cwd=ROOT,
    ) as child:
        try:
            ready, _, _ = select.select([child.stdout], [], [], 5)
            require(ready, "The owned MQTT relay did not bind on loopback")
            started = child.stdout.readline()
            state = json.loads(started)
            require(state["pid"] == child.pid and state["broker_port"] == broker_port,
                    "Unexpected original MQTT relay identity")
            (directory / "relay-ready.json").write_bytes(started)
            yield state
        finally:
            if child.poll() is None:
                child.terminate()
            try:
                code = child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                code = child.wait(timeout=5)
            save(directory / "relay-terminal.json", {"argv": command, "pid": child.pid, "exit_code": code})


def plan_for(directory, role, inputs, products, shape, recipe, mqtt):
    # A fresh local database cannot resume another benchmark round's persistent broker session.
    client_prefix = "foundation" + sha256(directory.name.encode()).hexdigest()[:16]
    return {
        "role": role, "points": 1, "period_ms": recipe["period_ms"], "source_sha256": inputs["source_sha256"],
        **selection_contract(inputs),
        "runtime_storage_bytes": 512 * 1024 * 1024, "align_peer_start": True,
        "host": products["host"], "image": products["image"],
        "peer": inputs["peer"], "validator": inputs["validator"], "channels": [inputs["channel"]],
        "fanout": {**shape, **recipe["observation"], "image": products["thingsboard"], "ports": mqtt["ports"],
                   "client_prefix": client_prefix,
                   "acks": str(directory / "broker")},
    }


def run_round(directory, role, inputs, products, shape, recipe, broker_port):
    """Run the real actor and its independent broker, then verify their results together."""
    directory.mkdir()
    plan, output = directory / "schedule.json", directory / "output"
    with relay(directory, broker_port, shape) as mqtt:
        save(plan, plan_for(directory, role, inputs, products, shape, recipe, mqtt))
        terminal = execute(["node", str(BENCHMARK), str(plan), str(output)], directory, ROOT / "target",
                           ROUND_TIMEOUT_SECONDS, separate_stderr=True, environment={**os.environ, "TMPDIR": str(directory)})
        save(directory / "terminal.json", terminal)
    if terminal["state"] != "PASSED":
        lines = Path(terminal["stderr"]["path"]).read_text(errors="replace").splitlines()
        return {"state": terminal["state"], "exit_code": terminal["exit_code"], "detail": "\n".join(lines[-10:])}
    return read_round(directory, role, inputs, products, shape, recipe, broker_port)


def quota_amount(raw):
    amount = int(raw)
    require(amount >= 0 and str(amount) == raw, "Invalid actual lossless quota amount")
    return amount


def queue_windows(readback, apps, ack_counts):
    """Check actual per-app queue limits, retention, refusal and final progress."""
    captures = {key: readback[key] for key in ("initial", "final", "drained")}
    require(all(len(values) == len(apps) for values in captures.values()), "Incomplete installed queue capture")
    selected = []
    for lane, app in enumerate(apps):
        initial, final, drained = (values[lane] for values in captures.values())
        owner = initial["ownerId"], initial["configurationRevision"]
        require(all(row["appId"] == app and row["connected"] is True and row["accepting"] is True
                    and (row["ownerId"], row["configurationRevision"]) == owner for row in (initial, final, drained)),
                "A destination lost its installed app queue owner")
        usages = [row["retention"]["ordinaryBytes"] for row in (initial, final, drained)]
        byte_counts = [{key: quota_amount(meter[key]) for key in ("used", "peak", "limit", "available")}
                       for meter in usages]
        require(all(row["used"] <= row["peak"] <= row["limit"]
                    and row["available"] + row["used"] == row["limit"] for row in byte_counts),
                "An application exceeded its actual retained-byte limit")
        completed = [quota_amount(row["progress"]["completions"]["brokerAcknowledged"])
                     for row in (initial, final, drained)]
        require(0 < completed[0] < completed[1] <= completed[2] and completed[-1] >= ack_counts[lane]
                and drained["progress"]["hasPendingWork"] is False, "A destination did not progress or drain")
        refusals = {name: drained["retention"][name] for name in ("refusals", "ordinaryAdmissionRefusals")}
        require(all(quota_amount(value) == 0 for row in refusals.values() for value in row.values()),
                "The actual queue refused work in this registered delivery workload")
        selected.append({"app": app, "retained": byte_counts, "broker_completions": completed,
                         "refusals": refusals})
    return selected


def read_round(directory, role, inputs, products, shape, recipe, broker_port):
    """Replay the actual Gateway, native images, physical input, queue owners and real MQTT frames."""
    plan, output = directory / "schedule.json", directory / "output"
    terminal = read_receipt(directory / "terminal.json")
    require(terminal["state"] == "PASSED" and type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and terminal["argv"] == ["node", str(BENCHMARK), str(plan), str(output)]
            and terminal["cwd"] == str(ROOT) and terminal["target"] == str(ROOT / "target")
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit")),
            "Delivery proof needs the actual successful Gateway fixture terminal")
    for stream in ("log", "stderr"):
        verified_reference(terminal[stream])
    mqtt = read_receipt(directory / "relay-ready.json")
    relay = read_receipt(directory / "relay-terminal.json")
    require(relay == {"argv": relay_command(directory / "broker", broker_port, shape),
                      "pid": mqtt["pid"], "exit_code": 0}
            and mqtt["broker_port"] == broker_port and mqtt["slow_ack_delay_ms"] == shape["slow_ack_delay_ms"]
            and len(mqtt["ports"]) == len(set(mqtt["ports"])) == shape["destinations"]
            and all(type(port) is int and 0 < port < 65536 for port in mqtt["ports"]),
            "The original independent MQTT connections did not match the registered topology")
    data = read_receipt(plan)
    require(data == plan_for(directory, role, inputs, products, shape, recipe, mqtt),
            "Scheduled delivery inputs differ from this build and physical topology")
    report = read_receipt(output / "report.json")
    trace = output / "delivery-actor.tsv"
    require(report["state"] == "PASSED" and report["scope"] == shape["scope"] + "_observation"
            and report["source_sha256"] == inputs["source_sha256"] and report["role"] == role and report["points"] == 1
            and report["configuration_sha256"] == digest(output / "gateway.toml")
            and report["delivery_sha256"] == digest(trace)
            and report["artifacts"] == [data[key] for key in ("host", "image", "peer", "validator")]
                                       + data["channels"] + [data["fanout"]["image"]],
            "The measured Gateway did not use the selected Cargo artifacts and physical inputs")
    channel, = report["channels"]
    device, = channel["actual_devices"]
    row, = read_receipt(output / "sqlite-readback.json")
    require(row == {"channel_id": channel["id"], "points": 1, "devices": 1}, "Wrong original durable device")
    retirement = read_receipt(output / "process-retirement.json")
    physical, = retirement["peers"]
    require(retirement["gateway"] == {"code": 0, "signal": None} and physical["drain"] is True
            and physical["signal"] == "SIGTERM", "Original Gateway or Modbus peer did not retire normally")
    queue = read_receipt(output / "delivery-queues.json")
    apps = [item["id"] for item in queue["apps"]]
    require(len(apps) == len(set(apps)) == shape["destinations"]
            and [item["name"] for item in queue["apps"]] == [f"foundation-fan-out-{lane}" for lane in range(len(apps))],
            "The delivery observation does not cover the selected independent destinations")
    actor = actor_attempts(trace, set(apps))
    observed = [independent_receipts(directory / "broker" / f"lane-{lane}.jsonl", lane,
                                     shape["slow_ack_delay_ms"] if lane == 1 else 0) for lane in range(len(apps))]
    stimuli = physical_stimuli(output / "channel-1-peer.jsonl")
    tail_path = output / "delivery-window-tail.json"
    require(report["delivery_tail_sha256"] == digest(tail_path), "Original post-window delivery proof changed")
    tail = read_receipt(tail_path)
    watermark, after = tail["watermark"], tail["after"]
    acknowledgement = observed[0].get((after["value"], "observation"))
    require(watermark["value"] in stimuli and after["value"] in stimuli
            and watermark["generation"] == 65535 - watermark["value"]
            and stimuli[after["value"]] > stimuli[watermark["value"]]
            and acknowledgement is not None
            and all(acknowledgement[key] == after[key] for key in ("connection", "packet")),
            "The completed delivery window has no independent acknowledgement for a later physical reply")
    samples = delivery_rows([actor[app] for app in apps], observed, stimuli, device,
                            recipe["observation"]["warmup_seconds"], recipe["observation"]["measurement_seconds"],
                            shape["slow_ack_delay_ms"])
    residency = read_receipt(output / "resident-owners.json")
    require(all(int(row["native"]["images"]["used"]) >= 2 and int(row["native"]["bytes"]["used"]) > 0
                and int(row["retained"]["retained"]["used"]) >= 0 for row in residency.values()),
            "The measured workload lost the original dynamic or retained owners")
    resources = read_receipt(output / "process-resources.json")
    start, end = (resources[coordinate] for coordinate in ("start", "end"))
    require(int(end["monotonic_ns"]) > int(start["monotonic_ns"]) and 0 <= start["cpu_time_ns"] <= end["cpu_time_ns"]
            and all(type(row[key]) is int and row[key] > 0 for row in (start, end)
                    for key in ("rss_bytes", "open_file_descriptors", "threads")),
            "The original Gateway omitted usable process resource samples")
    ingress = output / "ingress.tsv"
    require(report["ingress_sha256"] == digest(ingress), "Original ingress trace changed")
    ingress_summary = ingress_samples(ingress, recipe["observation"])
    require(ingress_summary["failed"] == 0 and ingress_summary["accepted"] > 0
            and ingress_summary.get("committed_batch_ids"), "The measured input lacked successful original publication")
    return {"state": "PASSED", "exit_code": 0, "source_sha256": inputs["source_sha256"],
            "ingress": ingress_summary, "resources": resources, "residency": residency,
            "queues": queue_windows(queue, apps, list(map(len, observed))), **samples}

def compare_delivery(pairs, shape, comparison):
    """Apply the same throughput floor to the genuinely delayed destination."""
    result = compare(pairs, comparison)
    if shape["scope"] == "fan_out":
        return result
    matched = [pair for pair in pairs if pair["thermal_match"]]
    ratio = None
    if matched:
        rates = {}
        for role in ("baseline", "candidate"):
            rounds = [pair["results"][role] for pair in matched]
            rates[role] = median(Fraction(row["destinations"][1]["accepted"], row["window_ns"]) for row in rounds)
        ratio = rates["candidate"] / rates["baseline"]
    meets = ratio is not None and ratio * 100 >= comparison["throughput_retained_percent_minimum"]
    return {**result, "slow_throughput_ratio": float(ratio) if ratio is not None else None,
            "complete": result["complete"] and meets}


def compare_builds(configurations, registry, *, archived=False):
    baseline, candidate = (configurations[role] for role in ("baseline", "candidate"))
    observed = [FROZEN_OBSERVATION_FEATURE.split("/", 1)[1]]
    require(baseline.keys() == candidate.keys() == {"host", "image", "thingsboard"}
            and baseline["host"]["features"] == observed
            and candidate["host"]["features"] == (observed if archived else [])
            and all(baseline[part]["profile"] == unit["profile"]
                    and unit["profile"]["opt_level"] == registry["host_profile"]["opt_level"]
                    for part, unit in candidate.items())
            and all(not config[part]["features"] for config in configurations.values()
                    for part in ("image", "thingsboard")),
            "The delivery roles use different Release profiles or unregistered Cargo features")


def summary(index, observations, registry):
    return {
        "suite": "foundation", "scope": list(SCOPES), "profile": registry["host_profile"],
        "source_sha256": index["source_sha256"]["candidate"], "baseline_commit": index["baseline_commit"],
        "baseline_source_sha256": index["source_sha256"]["baseline"],
        "baseline_overlay_sha256": index["baseline_overlay_sha256"], "compiler": index["compiler"],
        "machine": index["machine"], "broker": index["broker"], "observations": observations,
        "products": {role: {name: artifact["sha256"] for name, artifact in artifacts.items()}
                     for role, artifacts in index["products"].items()},
        "cargo_events_sha256": index["cargo_events_sha256"],
        "complete": ([{key: row[key] for key in ("scope", "destinations", "slow_ack_delay_ms")}
                      for row in observations] == shapes(registry)
                     and all(row["complete"] and len(row["pairs"]) == index["pairs"]
                             and all(outcome["state"] == "PASSED" for pair in row["pairs"]
                                     for outcome in pair["results"].values()) for row in observations)),
    }


def verify_delivery(receipt, registry, sources):
    """Replay every registered shape through the actual artifacts and original raw observations."""
    index = read_receipt(receipt)
    work = inside(receipt.parent / WORK_DIRECTORY)
    requested, comparison = shapes(registry), registry["comparison"]
    require(index["schema_version"] == 2 and index["shapes"] == requested
            and index["broker"] == MOSQUITTO and 0 < index["broker_port"] < 65536
            and type(index["pairs"]) is int and index["pairs"] >= comparison["minimum_pairs"]
            and index["compiler"] == toolchain() and index["machine"] == platform.machine(),
            "Delivery measurements lack a registered topology, pairs or the current compiler")
    local = index["inputs_sha256"]
    require(set(local) <= sources.keys() and all(sources[path] == expected for path, expected in local.items())
            and {path.relative_to(ROOT).as_posix() for path in observer_inputs(registry)} <= local.keys()
            and source_identity(local) == index["source_sha256"]["candidate"], "Delivery input sources differ")
    commit, original, _, observer = baseline_sources(registry, "fan_out")
    baseline = {**original, **observer}
    require(index["baseline_commit"] == commit and source_identity(original) == index["source_sha256"]["baseline"]
            and source_identity(baseline) == index["baseline_overlay_sha256"]
            and all(digest(work / "baseline" / path) == expected for path, expected in baseline.items()),
            "Delivery used a different original Git source or observer placement")
    inputs = index["inputs"]
    require(set(inputs) == {"peer", "validator", "workbook"}, "Unexpected source of external delivery inputs")
    for name in ("peer", "validator"):
        verified_executable(inputs[name])
    require(verified_reference(inputs["workbook"]) == work / "channel-1.xlsx", "Unexpected real delivery workbook")
    products = index["products"]
    require(set(products) == {"baseline", "candidate"}, "Delivery build roles changed")
    configurations = {}
    for role, artifacts in products.items():
        checkout, target = (ROOT, ROOT / "target") if role == "candidate" else (work / "baseline", work / "baseline-target")
        output = work / f"{role}-build"
        features = () if role == "candidate" else (FROZEN_OBSERVATION_FEATURE,)
        configurations[role] = verify_build(output, checkout, target, features,
                                            {"image": MODBUS_IMAGE, "thingsboard": THINGSBOARD}, artifacts)
    compare_builds(configurations, registry)
    require(index["cargo_events_sha256"] == {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
            "Original delivery Cargo events changed")
    channel = {"channel": 1, "point_rows": 1, **inputs["workbook"]}
    recipe = recipe_for(registry)
    previous_end, observed = None, []
    for shape in requested:
        pairs = []
        for number in range(1, index["pairs"] + 1):
            order, results = execution_order(number), {}
            for role in order:
                directory = inside(work / f"{identity(shape)}-{number}-{role}")
                terminal = read_receipt(directory / "terminal.json")
                previous_end = ordered_measurement_end(terminal, previous_end)
                selected = {"peer": inputs["peer"], "validator": inputs["validator"], "channel": channel,
                            "source_sha256": index["source_sha256"][role], **installed_role(role)}
                results[role] = read_round(directory, role, selected, products[role], shape, recipe, index["broker_port"])
            pairs.append({"pair": number, "order": order, "results": results})
        observed.append({**shape, **compare_delivery(pairs, shape, comparison)})
    return summary(index, observed, registry)


def paired_delivery(work, registry, peer, validator, *, selected=None, pairs=None):
    """Build each source once and alternate the authentic delivery and slow-sink rounds."""
    require(all(path.is_file() and os.access(path, os.X_OK) for path in (peer, validator)),
            "The delivery workloads require their independent Modbus peer and XML validator")
    shapes_to_run = shapes(registry) if selected is None else selected
    comparison = registry["comparison"]
    count = comparison["minimum_pairs"] if pairs is None else pairs
    require(shapes_to_run and len({identity(shape) for shape in shapes_to_run}) == len(shapes_to_run)
            and all(shape in shapes(registry) for shape in shapes_to_run) and count > 0,
            "Requested delivery coordinates differ from the registered shapes")
    work.mkdir()
    required = observer_inputs(registry)
    sources = workspace_inputs(work / "source-before", required)
    checkout = work / "baseline"
    base, frozen, staged, _, _ = stage_baseline(checkout, registry, scope="fan_out")
    configured = registry["host_profile"]
    profile = release_profile(ROOT)
    require(configured["cargo_profile"] == "release" and release_profile(checkout) == profile
            and all(profile.get(key.replace("_", "-")) == value for key, value in configured.items()
                    if key != "cargo_profile")
            and digest(checkout / "rust-toolchain.toml") == sources["rust-toolchain.toml"],
            "Delivery builds must use the approved Release profile and compiler")
    compiler = subprocess.check_output(["rustup", "show", "active-toolchain"], cwd=ROOT, text=True,
                                       timeout=15).split()[0]
    environment = {**os.environ, "RUSTUP_TOOLCHAIN": compiler, "CARGO_TARGET_DIR": str(ROOT / "target")}
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    additional = {"thingsboard": THINGSBOARD}
    roles = {
        "baseline": build(work / "baseline-build", checkout, baseline_build_environment(work, environment),
                          features=(FROZEN_OBSERVATION_FEATURE,), additional_images=additional),
        "candidate": build(work / "candidate-build", ROOT, environment, features=(), additional_images=additional),
    }
    compare_builds({role: entry[1] for role, entry in roles.items()}, registry)
    origins = {"baseline": source_identity(frozen), "candidate": source_identity(sources)}
    table = work / "channel-1.xlsx"
    workbook(table, 1, 1, names=(METER, REGISTER))
    inputs = {"peer": artifact(peer), "validator": artifact(validator), "workbook": artifact(table)}
    channel = {"channel": 1, "point_rows": 1, **inputs["workbook"]}
    recipe = recipe_for(registry)
    observed = []
    with mosquitto(work / "mosquitto") as port:
        for shape in shapes_to_run:
            rows = []
            for number in range(1, count + 1):
                order, results = execution_order(number), {}
                for role in order:
                    directory = work / f"{identity(shape)}-{number}-{role}"
                    selected_inputs = {"peer": inputs["peer"], "validator": inputs["validator"],
                                       "channel": channel, "source_sha256": origins[role], **installed_role(role)}
                    try:
                        results[role] = run_round(directory, role, selected_inputs, roles[role][0], shape, recipe, port)
                    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                        results[role] = {"state": "FAILED", "detail": str(error).replace(str(work) + "/", "")}
                    result = results[role]
                    print(f"{identity(shape)} pair {number} {role} {result['state']} {result.get('detail', '')}",
                          file=sys.stderr, flush=True)
                rows.append({"pair": number, "order": order, "results": results})
                if any(result["state"] != "PASSED" for result in results.values()):
                    break
            observed.append({**shape, **compare_delivery(rows, shape, comparison)})
            if len(rows) != count or any(result["state"] != "PASSED" for result in rows[-1]["results"].values()):
                break
    require(sources == workspace_inputs(work / "source-after", required),
            "The primary workspace changed during delivery measurement")
    index = {
        "schema_version": 2, "shapes": shapes_to_run, "pairs": count, "source_sha256": origins,
        "inputs_sha256": sources, **base, "baseline_overlay_sha256": source_identity(staged),
        "inputs": inputs, "machine": platform.machine(), "compiler": toolchain(),
        "broker": MOSQUITTO, "broker_port": port, "products": {role: data[0] for role, data in roles.items()},
        "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in roles},
    }
    save(work.parent / RECEIPT, index)
    return summary(index, observed, registry)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--modbus-peer", type=Path, required=True)
    parser.add_argument("--validator", type=Path, required=True)
    parser.add_argument("--destinations", type=int, action="append", help="select registered sockets for a rehearsal")
    parser.add_argument("--pairs", type=int, help="rehearse fewer pairs without qualifying the workloads")
    args = parser.parse_args()
    try:
        registry = read_receipt(REGISTRY)
        selected = [shape for shape in shapes(registry) if shape["destinations"] in args.destinations] \
            if args.destinations else None
        with TemporaryDirectory(prefix="foundation-delivery-", dir=ROOT / "target") as temporary:
            directory = Path(temporary)
            result = paired_delivery(directory / WORK_DIRECTORY, registry, args.modbus_peer.resolve(strict=True),
                                     args.validator.resolve(strict=True), selected=selected, pairs=args.pairs)
            if result["complete"]:
                sources = workspace_inputs(directory / "current-source", observer_inputs(registry))
                require(result == verify_delivery(directory / RECEIPT, registry, sources),
                        "Delivery report differs from its independently replayed observations")
            print(json.dumps(result, sort_keys=True))
            return 0 if result["complete"] else 1
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Delivery observation failed: {error}\n")


if __name__ == "__main__":
    sys.exit(main())
