"""Read actual workload-specific preparation events from both paired product roles."""
from decimal import Decimal, InvalidOperation
import json
from pathlib import Path

from build_receipt import source_identity
from evidence import ROOT, digest, evaluate, require
from execution import MAXIMUM_LOG_BYTES
from performance.observe_zero_rules import BENCHMARK, BENCHMARK_INPUTS, MODBUS_IMAGE, selection_contract, verify_build
from performance.paired_receipt import (ACTIVE_ABI_HEADER, FROZEN_ABI_HEADER, ROUNDS,
                                        inside, read_receipt, source_input, verified_executable, verified_reference)
from performance.stage_observer import baseline_sources

RECEIPT_ENV = "NG_GATEWAY_COLLECTION_PREPARE_RECEIPT"
LOCAL_RECEIPT = "collection-prepare-receipt.json"
SCOPE = "collection_prepare"
PHASES = ("initial", "steady", "reconnect", "reconfigured")


def integer(text, *, positive=False):
    require(text.isascii() and text.isdecimal() and len(text) <= 20
            and (text == "0" or not text.startswith("0")), "Invalid preparation coordinate or counter")
    value = int(text)
    require(value <= 2**64 - 1 and (not positive or value > 0), "Preparation integer outside its physical domain")
    return value


def verify_products(manifest, role, baseline=None):
    """Bind real compiler-selected outputs and reverse the observer-only overlay."""
    terminal_path = verified_reference(manifest["build_terminal"])
    logs = verified_reference(manifest["cargo_events"])
    checkout = Path(manifest["checkout"])
    if role == "candidate":
        require(checkout == ROOT, "Preparation candidate must use the main workspace")
    else:
        checkout = inside(checkout)
    directory = terminal_path.parent
    target = ROOT / "target" if role == "candidate" else checkout.parent / "baseline-target"
    require(logs == directory / "cargo.jsonl" and terminal_path == directory / "terminal.json",
            "Preparation build did not retain its actual Cargo terminal and artifact list")
    configuration = verify_build(directory, checkout, target, (), {"image": MODBUS_IMAGE},
                                 {"host": manifest["host"], "image": manifest["driver"]})
    require(configuration == manifest["feature_selection"][role]
            and all(not unit["features"] for unit in configuration.values()),
            f"Preparation Cargo configuration differs for {role}")

    originals = read_receipt(verified_reference(manifest["authored_source_inputs"]))
    overlay = read_receipt(verified_reference(manifest["overlay_source_inputs"]))
    header = FROZEN_ABI_HEADER if role == "baseline" else ACTIVE_ABI_HEADER
    authored = {name: sha for name, sha in originals["inputs_sha256"].items() if source_input(name, header)}
    resulting = {name: sha for name, sha in overlay["inputs_sha256"].items() if source_input(name, header)}
    before, after = overlay["before_sha256"], overlay["after_sha256"]
    require(set(before) <= set(after) and all(source_input(name, header) for name in after)
            and overlay["origin_source_sha256"] == manifest["origin_source_sha256"]
            and source_identity(overlay["inputs_sha256"]) == manifest["instrumented_source_sha256"]
            and all(resulting[name] == sha for name, sha in after.items()),
            "Unverifiable instrumented source overlay")
    for name, sha in resulting.items():
        path = checkout / name
        require(path.is_relative_to(checkout) and ".." not in Path(name).parts
                and (not path.exists() if sha is None else digest(inside(path)) == sha),
                f"Measured preparation source changed: {name}")
    for name in after:
        resulting.pop(name)
    resulting.update(before)
    require(resulting == authored, "Preparation overlay contains other authored source changes")
    if role == "candidate":
        require(not before and not after
                and source_identity(originals["inputs_sha256"]) == manifest["origin_source_sha256"],
                "Preparation products did not use the exact main-workspace observer source")
    else:
        commit, pinned, expected_before, expected_after = baseline
        require(manifest["baseline_commit"] == commit and authored == pinned
                and before == expected_before and after == expected_after
                and source_identity(pinned) == manifest["origin_source_sha256"],
                "Preparation control does not match the approved Git tree and exact observer patch")
    return authored


def accepted_points(path, channel):
    """Read the original success counter for the exact measured channel."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Preparation metrics exceed their size limit")
    prefix = "ng_gateway_southward_point_read_total{"
    count = 0
    for line in path.read_text().splitlines():
        if not line.startswith(prefix):
            continue
        labels, delimiter, value = line.removeprefix(prefix).partition("}")
        if delimiter and f'channel_id="{channel}"' in labels.split(",") and 'result="success"' in labels.split(","):
            try:
                samples = Decimal(value.strip())
            except InvalidOperation as error:
                raise ValueError("Invalid accepted preparation point counter") from error
            require(samples.is_finite() and samples >= 0 and samples == samples.to_integral_value(),
                    "Invalid accepted preparation point counter")
            count += int(samples)
    return count


def read_round(row, role, manifest, recipe, used, *, full):
    """Replay the current actuator's raw program, peer, counter and retirement outputs."""
    names = {"events", "peer", "schedule", "terminal", "process_resources", "phase_readback",
             "throughput", "steady_start", "steady_end", "resident", "retirement", "gateway_report", "sqlite"}
    contract = selection_contract(manifest)
    trace_role = "candidate" if contract else role
    if trace_role == "candidate" and (full or "image_events" in row):
        names.add("image_events")
    require(set(row) == names, "Incomplete workload-specific preparation run evidence")
    files = {key: verified_reference(value) for key, value in row.items()}
    checksum = row["events"]["sha256"]
    require(checksum not in used, "Repeated raw preparation trace")
    used.add(checksum)
    persistent = manifest["interface"] == "native_c_v3"
    result = evaluate("preparation", path=str(files["events"]), role=trace_role,
                      image=str(files["image_events"]) if "image_events" in files else None,
                      full=full, persistent=persistent)
    result["role"] = role

    output = files["events"].parent
    terminal = read_receipt(files["terminal"])
    planned = read_receipt(files["schedule"])
    host = verified_reference(manifest["host"])
    image = verified_reference(manifest["driver"])
    harness = verified_reference(recipe["harness"])
    peer = verified_executable(recipe["peer"])
    workbook = verified_reference(recipe["workbook"])
    require(terminal["cwd"] == str(ROOT) and terminal["state"] == "PASSED"
            and type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit"))
            and terminal["argv"] == ["node", str(harness), str(files["schedule"]), str(output)],
            "Preparation evidence did not execute its actual workload successfully")
    for stream in ("log", "stderr"):
        verified_reference(terminal[stream])
    report = read_receipt(files["gateway_report"])
    channels = planned["channels"]
    observation = {**recipe["observation"], **({"image_allocations": True} if "image_events" in files else {}),
                   **({"persistent_plan": True} if persistent else {})}
    require(planned["role"] == role and planned["source_sha256"] == manifest["origin_source_sha256"]
            and selection_contract(planned) == contract
            and verified_reference(planned["host"]).samefile(host)
            and verified_reference(planned["image"]).samefile(image)
            and verified_executable(planned["peer"]) == peer
            and verified_executable(planned["validator"]) == verified_executable(recipe["validator"])
            and planned["preparation"] == observation and len(channels) == 1
            and verified_reference({key: channels[0][key] for key in ("path", "sha256")}) == workbook
            and planned["align_peer_start"] is True
            and planned["points"] == channels[0]["point_rows"] == recipe["topology"]["points"]
            and planned["period_ms"] == recipe["topology"]["period_ms"],
            "Actual preparation inputs differ from the approved physical workload")
    require(report["state"] == "PASSED" and report["scope"] == "collection_prepare_observation"
            and report["role"] == role and report["source_sha256"] == planned["source_sha256"]
            and report["points"] == planned["points"] and report["preparation_sha256"] == checksum
            and ("image_events" not in files or report["preparation_image_sha256"] == row["image_events"]["sha256"])
            and report["artifacts"] == [planned[key] for key in ("host", "image", "peer", "validator")] + channels,
            "Actual preparation process report differs from its bound artifacts")
    actual_channel, = report["channels"]
    database, = read_receipt(files["sqlite"])
    require(database == {"channel_id": actual_channel["id"], "devices": recipe["topology"]["devices"],
                         "points": planned["points"]},
            "The same Gateway did not persist the expected one-channel topology")

    phases = read_receipt(files["phase_readback"])
    require([entry["phase"] for entry in phases] == list(PHASES), "Missing actual management preparation phase")
    ranges = []
    revisions = []
    for entry in phases:
        active = entry["configuration"]
        require(active["state"] == "active" and active["channelId"] == actual_channel["id"]
                and active["appliedRevision"] == active["desiredRevision"],
                "Observed Gateway configuration was not durably active")
        revisions.append(integer(active["desiredRevision"], positive=True))
        start, end = entry["first_peer_read"], entry["last_peer_read"]
        require(type(start) is int and type(end) is int and 0 < start <= end
                and (not ranges or ranges[-1][1] < start),
                "Peer readbacks do not identify nonoverlapping observed phase intervals")
        ranges.append((start, end))
    require(revisions[0] == revisions[1] == revisions[2] and revisions[3] > revisions[2],
            "Reconnection or reconfiguration lacks its actual Gateway revision readback")
    retired_peer_read = phases[2]["retired_peer_read"]
    require(type(retired_peer_read) is int and ranges[1][1] <= retired_peer_read < ranges[2][0],
            "The old physical connection has no read boundary between steady state and the reconnected session")

    require(files["peer"].stat().st_size <= MAXIMUM_LOG_BYTES, "Preparation peer trace exceeds its size limit")
    read_count = 0
    reconnect_events = []
    with files["peer"].open("rb") as stream:
        first = read_line(stream.readline())
        last = None
        for line in stream:
            last = read_line(line)
            if "function" in last:
                require(last["function"] == 3 and type(last["reads"]) is int and last["reads"] == read_count + 1,
                        "Independent Modbus read sequence was incomplete or changed")
                read_count = last["reads"]
            elif persistent and last.get("active") == 0 and ranges[0][0] <= read_count < ranges[1][1]:
                raise ValueError("The live steady interval lost its original Modbus session")
            elif ranges[1][1] <= read_count < ranges[2][0]:
                reconnect_events.append((read_count, last.get("active")))
    require(first.get("mode") == "tcp" and first.get("library") == "3.2.0"
            and reconnect_events == [(retired_peer_read, 0), (retired_peer_read, 1)]
            and last is not None and last["reads"] == read_count >= ranges[-1][1]
            and last["active"] == 0 and last["writes"] == 0,
            "Independent Modbus peer did not actually reconnect and retire after its reads")
    retirement = read_receipt(files["retirement"])
    retired, = retirement["peers"]
    require(retirement["gateway"] == {"code": 0, "signal": None}
            and retired["signal"] == "SIGTERM" and retired["drain"] is True,
            "Preparation workload did not retire its original owners")

    score = read_receipt(files["throughput"])
    initial = integer(score["started_ns"], positive=True)
    final = integer(score["finished_ns"], positive=True)
    accepted = accepted_points(files["steady_end"], actual_channel["id"]) - accepted_points(
        files["steady_start"], actual_channel["id"])
    require(accepted == score["accepted_samples"] > 0 and final > initial,
            "Preparation throughput differs from the current Gateway's actual counters")

    series = read_receipt(files["process_resources"])
    start, end = series["start"], series["end"]
    resource_fields = ("rss_bytes", "threads", "open_file_descriptors")
    require(integer(start["monotonic_ns"], positive=True) <= initial < final <= integer(end["monotonic_ns"], positive=True)
            and end["cpu_time_ns"] >= start["cpu_time_ns"]
            and all(type(sample[key]) is int and sample[key] > 0 for sample in (start, end) for key in resource_fields),
            "Preparation process did not yield actual resource observations")
    resident = read_receipt(files["resident"])
    require(all(int(sample["native"]["images"]["used"]) > 0 and int(sample["native"]["bytes"]["used"]) > 0
                and int(sample["retained"]["retained"]["used"]) >= 0 for sample in resident.values()),
            "Original image residency or retained ownership was missing")
    result["throughput"] = {"accepted_samples": accepted, "window_ns": final - initial}
    result["thermal_observations"] = [start["thermal_state"], end["thermal_state"]]
    result["process_resources"] = series
    return result


def read_line(line):
    from evidence import unique_object
    require(line and line.endswith(b"\n"), "Incomplete independent Modbus peer record")
    return json.loads(line, object_pairs_hook=unique_object)


def verify_preparation_pairs(index, registry, *, sources=None, candidate_sha=None, full=False):
    """Replay raw preparation evidence through the same verifier in the worker and final receipt."""
    doc = read_receipt(index)
    contract = registry["workloads"][SCOPE]
    require(doc["schema_version"] == 4 and doc["scope"] == SCOPE and doc["profile"] == "release"
            and contract["raw"] == ["generation_and_preparation_ids", "plan_build_count", "plan_build_latency_ns", "allocated_bytes"],
            "Preparation input or approved workload definition differs")
    roles = doc["roles"]
    require(set(roles) == ROUNDS, "Expected exactly the baseline and candidate roles")
    manifests = {role: read_receipt(verified_reference(roles[role])) for role in roles}
    baseline, candidate = manifests["baseline"], manifests["candidate"]
    require(baseline["origin_source_sha256"] != candidate["origin_source_sha256"]
            and baseline["interface"] == "rust_dynamic" and candidate["interface"] == "native_c_v3",
            "Preparation pair does not distinguish the frozen reference and candidate interfaces")
    if candidate_sha is not None:
        require(candidate["origin_source_sha256"] == candidate_sha, "Preparation run belongs to another candidate source")
    verify_products(baseline, "baseline", baseline_sources(registry, SCOPE))
    measured_sources = verify_products(candidate, "candidate")
    if sources is not None:
        authored = {path: sha for path, sha in sources.items() if source_input(path)}
        require(measured_sources == authored, "Preparation run did not build the current authored Rust, Cargo and ABI inputs")

    recipe = read_receipt(verified_reference(doc["recipe"]))
    harness_modules = {path.name: path for path in BENCHMARK_INPUTS}
    harness = {BENCHMARK.name: recipe["harness"], **recipe["harness_modules"]}
    require(recipe["harness_modules"].keys() == harness_modules.keys() - {BENCHMARK.name}
            and all(verified_reference(harness[name]) == path and (
                sources is None or sources[path.relative_to(ROOT).as_posix()] == harness[name]["sha256"])
                for name, path in harness_modules.items()), "Preparation fixture modules differ from their current source")
    comparison = registry["comparison"]
    observation = {key: registry["observation"][key] for key in ("warmup_seconds", "measurement_seconds")}
    require(recipe["profile"] == registry["host_profile"] and recipe["observation"] == observation
            and recipe["topology"] == registry["workloads"]["zero_rules"]["baseline_topology"],
            "Preparation recipe changed the agreed controlled one-channel workload")
    require(comparison["minimum_pairs"] == 5 and comparison["throughput_retained_percent_minimum"] == 95,
            "Preparation comparison changed its approved paired throughput limits")
    require(all(recipe["feature_selection"]["baseline"][part]["profile"]
                == recipe["feature_selection"]["candidate"][part]["profile"] for part in ("host", "image")),
            "Preparation build profiles differ between the two measured roles")
    for value in manifests.values():
        require(value["machine"] == recipe["machine"] and value["toolchain"] == recipe["toolchain"]
                and value["target"] == recipe["target"] and value["feature_selection"] == recipe["feature_selection"]
                and value["observer"] == recipe["observer"] and value["profile"] == recipe["profile"],
                "Preparation side used different execution or observer inputs")
        verified_reference(value["overlay_source_inputs"])
    minimum = comparison["minimum_pairs"] if full else 1
    require(len(doc["pairs"]) >= minimum, "Too few independent preparation comparisons")
    used = set()
    results = []
    for number, pair in enumerate(doc["pairs"], 1):
        order = pair["order"]
        expected = ["baseline", "candidate"] if number % 2 else ["candidate", "baseline"]
        require(pair["pair"] == number and order == expected and set(pair["runs"]) == ROUNDS,
                "Preparation comparisons must follow the approved alternating order")
        results.append({"pair": number, "order": order, "results": {
            role: read_round(pair["runs"][role], role, manifests[role], recipe, used, full=full) for role in order}})
    return {"scope": SCOPE, "receipt_sha256": digest(index), "source_sha256": candidate["origin_source_sha256"],
            **evaluate("preparation_pairs", pairs=results, policy=comparison)}
