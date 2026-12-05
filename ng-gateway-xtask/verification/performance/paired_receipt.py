"""Recompute the recorded fixed Modbus result from its source-bound raw observations."""

from fractions import Fraction
import json
import os
from pathlib import Path
from statistics import median
import subprocess

from build_receipt import source_identity
from check import ROOT, digest, read_ledger, require, unique_object
from execution import MAXIMUM_LOG_BYTES
from performance.ingress import ingress_samples

RECEIPT_ENV = "NG_GATEWAY_P01_MODBUS_PAIR_RECEIPT"
ROUNDS = {"baseline", "candidate"}
COLLECTION = "ng-gateway-core/src/southward/ingress/collection.rs"
OBSERVER = "ng-gateway-core/src/performance_observer.rs"
ARCHIVED_INGRESS = Path(__file__).resolve().with_name("archive") / "p00-ingress.json"
require(digest(ARCHIVED_INGRESS) == "3aff0c30bd3fea1ceeeaa26cdb1954399a79e766095d1c24c9bd4b907474614d",
        "Frozen ingress feature manifest changed")
FROZEN_OBSERVATION_FEATURE, = json.loads(ARCHIVED_INGRESS.read_bytes())["cargo_features"]
ACTIVE_ABI_HEADER = "ng-gateway-sdk/abi/ng_gateway_plugin_v2.h"
FROZEN_ABI_HEADER = "ng-gateway-sdk/abi/ng_gateway_plugin_v1.h"
RAW_FILES = {"ingress.tsv", "peer.jsonl", "start.prom", "end.prom", "process-resources.json", "terminal.json"}


def approved_baseline(registry):
    """Use the Git reference approved independently of the workload recipe."""
    reference = registry["baseline_reference"]
    approved = read_ledger()["base"]
    require(reference["gateway_commit"] == approved["root"] and reference["ui_commit"] == approved["ui"],
            "The performance recipe must use the approved immutable Gateway and UI commits")
    return approved["root"]


def source_input(name, header=ACTIVE_ABI_HEADER):
    return name.endswith((".rs", "Cargo.toml", "Cargo.lock")) or name in {
        header, "ng-gateway-sdk/boot-contract",
        ".cargo/config", ".cargo/config.toml", "rust-toolchain.toml",
    }


def inside(name):
    path = ROOT / Path(name)
    require(path.resolve(strict=True) == path and ROOT in path.parents,
            f"Performance evidence is not a canonical workspace path: {name}")
    return path


def read_receipt(path):
    require(path.is_file() and path.stat().st_size <= MAXIMUM_LOG_BYTES,
            f"Invalid performance receipt: {path}")
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def verified_reference(entry):
    require(set(entry) == {"path", "sha256"}, "Invalid performance artifact reference")
    path = inside(entry["path"])
    require(path.is_file() and digest(path) == entry["sha256"], f"Performance artifact changed: {path}")
    return path


def verified_executable(entry):
    """Bind an independently supplied executable without extending receipt path access."""
    require(set(entry) == {"path", "sha256"}, "Invalid external executable reference")
    path = Path(entry["path"])
    require(path.is_absolute() and path.resolve(strict=True) == path
            and path.is_file() and os.access(path, os.X_OK),
            f"Performance executable is not a canonical executable: {path}")
    require(digest(path) == entry["sha256"], f"Performance executable changed: {path}")
    return path


def artifacts(manifest):
    folder = inside(manifest["cohort"])
    require({row["filename"] for row in manifest["artifacts"]} ==
            {"ng-gateway-bin", "libng_driver_modbus.dylib"},
            "Unexpected dynamic Modbus cohort")
    for artifact in manifest["artifacts"]:
        path = inside(folder / artifact["filename"])
        require(digest(path) == artifact["sha256"], f"Measured executable changed: {path}")


def candidate_source(binding, candidate, sources):
    authored = binding["inputs_sha256"]
    require(binding["workspace"] == str(ROOT)
            and binding["cargo_lock_sha256"] == sources["Cargo.lock"] == candidate["cargo_lock_sha256"]
            and source_identity(authored) == binding["main_source_sha256"] == candidate["frozen_source_sha256"]
            and candidate["features"] == [FROZEN_OBSERVATION_FEATURE],
            "The measured candidate belongs to different source or lock inputs")
    require(authored[OBSERVER] == sources[OBSERVER] == candidate["observer_sha256"],
            "The candidate used another observer")
    required = {path: sha for path, sha in sources.items() if source_input(path)}
    require(required == {path: sha for path, sha in authored.items() if source_input(path)},
            "The measured candidate's Rust, Cargo, toolchain or ABI input changed")
    collection = ROOT / COLLECTION
    require(digest(collection) == authored[COLLECTION],
            "The measured native ingress source changed")
    text = collection.read_text()
    native = text[text.index("fn finish_native("):]
    require(native.index("let ingress_started = IngressStart::observe();") < native.index(".receive_collection("),
            "The observer omits receipt of the native result")


def script_literal(source, prefix, suffix):
    matches = [line.removeprefix(prefix).removesuffix(suffix) for line in source.splitlines()
               if line.startswith(prefix) and line.endswith(suffix)]
    require(len(matches) == 1, "The retained Modbus script lacks one exact input binding")
    return inside(json.loads(matches[0]))


def round_business(case, trace, terminal, trial, cohort, manifest, observer, topology):
    """Recheck the archived process, payload, peer and management setup for this round."""
    script = inside(case / "collect.mjs")
    source = script.read_text()
    result_root = inside(case / "result")
    evidence = script_literal(source, "const evidence = ", ";")
    require(script_literal(source, "const result = ", ";") == result_root
            and script_literal(source, "const artifact = JSON.parse(await readFile(", ", 'utf8'));") == cohort
            and "const peerBinary = join(evidence, 'reference-modbus/libmodbus-reference-peer');" in source.splitlines()
            and "const workbook = join(evidence, 'performance/workbooks/host-modbus-device-points.xlsx');"
            in source.splitlines(), "The retained Modbus script names another cohort, peer or workload")
    peer = inside(evidence / "reference-modbus/libmodbus-reference-peer")
    workbook = inside(evidence / "performance/workbooks/host-modbus-device-points.xlsx")
    artifact_shas = {row["filename"]: row["sha256"] for row in manifest["artifacts"]}
    inputs = read_receipt(inside(result_root / "inputs.json"))
    require(inputs["source_sha256"] == manifest["frozen_source_sha256"]
            and inputs["host_sha256"] == artifact_shas["ng-gateway-bin"]
            and inputs["driver_sha256"] == artifact_shas["libng_driver_modbus.dylib"]
            and inputs["peer_sha256"] == digest(peer)
            and (inputs["trials"], inputs["warmupSeconds"], inputs["measureSeconds"], inputs["period"])
            == (1, observer["warmup_seconds"], observer["measurement_seconds"], topology["period_ms"]),
            "The observed Modbus process used different host, driver, peer or timing inputs")
    result_path = inside(trace.with_name("result.json"))
    result = read_receipt(result_path)
    layout = read_receipt(inside(trace.with_name("topology.json")))
    require(type(result["gateway_exit"]) is int and result["gateway_exit"] == 0
            and type(result["failed"]) is int and result["failed"] == 0
            and result["peer_version"] == "3.2.0" and result["source_scope"] == manifest["status"]
            and read_receipt(inside(result_root / "samples.json")) == [result]
            and result["topology"] == layout and layout["points"] == topology["points"]
            and layout["devices"] == topology["devices"] and layout["workbook_sha256"] == digest(workbook)
            and all(result[key] == value for key, value in trial["scraped"].items())
            and {"samples", "elapsed", "cycles", "throughput", "collect_cycle_seconds_upper"} == trial["scraped"].keys(),
            "The original Modbus business result failed or differs from its per-round evidence")
    peer_raw = inside(trace.with_name("peer.jsonl"))
    require(peer_raw.stat().st_size <= MAXIMUM_LOG_BYTES, "Modbus peer trace exceeds its size limit")
    with peer_raw.open() as stream:
        first = stream.readline()
        last = None
        for line in stream:
            last = line
    require(first and last, "The independent Modbus peer trace is empty or incomplete")
    ready = json.loads(first, object_pairs_hook=unique_object)
    require(ready["mode"] == "tcp" and ready["library"] == result["peer_version"],
            "The independent Modbus peer did not advertise the observed runtime")
    stopped = json.loads(last, object_pairs_hook=unique_object)
    require(stopped["active"] == 0 and stopped["reads"] > 0 and stopped["writes"] == 0,
            "The independent Modbus peer did not complete real reads and retire")
    log, diagnostic = (verified_reference(terminal[name]) for name in ("log", "stderr"))
    require(log == case / "command.log" and diagnostic == case / "command.stderr"
            and log.stat().st_size <= MAXIMUM_LOG_BYTES
            and f"trial 1: {result['cycles']} complete batches, {result['samples']} accepted samples," in log.read_text(),
            "The actual Modbus command log does not corroborate the original completion")
    return {"order": terminal["argv"][-1], "script": digest(script), "result": digest(result_path),
            "observed_inputs": digest(result_root / "inputs.json"), "command_log": digest(log),
            "peer": inputs["peer_sha256"], "workbook": layout["workbook_sha256"]}


def one_round(trial, order, observer, topology, cohort, manifest):
    """Recompute one named invocation and return its verified trace digest."""
    trace = inside(trial["raw_ingress"])
    require(trace.name == "ingress.tsv" and set(trial["sha256"]) == RAW_FILES,
            "Incomplete fixed Modbus raw artifacts")
    case = trace.parents[2]
    for name, checksum in trial["sha256"].items():
        path = case / name if name == "terminal.json" else trace.with_name(name)
        require(digest(inside(path)) == checksum, f"Recorded Modbus artifact changed: {path}")
    terminal = read_receipt(inside(case / "terminal.json"))
    require(terminal["cwd"] == str(ROOT) and terminal["state"] == "PASSED"
            and type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit"))
            and terminal["argv"] == [
                "node", str(case / "collect.mjs"), "1",
                str(observer["warmup_seconds"]), str(observer["measurement_seconds"]), order,
            ], "The recorded Modbus round does not prove a successful original invocation")
    measured = ingress_samples(trace, observer)
    require(measured == trial["ingress"] and measured["failed"] == 0,
            "Reported ingress differs from its original raw measurement")
    binding = round_business(case, trace, terminal, trial, cohort, manifest, observer, topology)
    return measured, trial["sha256"]["ingress.tsv"], binding


def check_zero_rule_limits(comparison):
    """Preserve the approved throughput minimum and the recorded latency thresholds."""
    limits = {"minimum_pairs": 5, "throughput_retained_percent_minimum": 95,
              "historical_zero_rules_ingress_p99_ratio_percent_maximum": 105,
              "zero_rules_ingress_p99_optimization_target_percent": 110}
    require(all(type(comparison.get(key)) is int and comparison[key] == value for key, value in limits.items()),
            "Zero-rule policy differs from the approved 5 pairs, 95% throughput, and 105%/110% latency limits")


def zero_rule_summary(frames, comparison):
    """Enforce throughput and calculate the independently tracked zero-rule latency target."""
    check_zero_rule_limits(comparison)
    rates = {name: median(Fraction(row["accepted"] * 10**9, row["duration_ns"]) for row in frames[name])
             for name in ROUNDS}
    p99 = {name: median(Fraction(row["p99_ns"]) for row in frames[name]) for name in ROUNDS}
    require(all(value > 0 for value in (*rates.values(), *p99.values())),
            "Zero-rule comparison has no measurable throughput or ingress p99")
    throughput = rates["candidate"] / rates["baseline"]
    latency = p99["candidate"] / p99["baseline"]
    require(throughput * 100 >= comparison["throughput_retained_percent_minimum"],
            "Zero-rule measured throughput is below its hard minimum")
    target = comparison["zero_rules_ingress_p99_optimization_target_percent"]
    meets_target = latency * 100 <= target
    summary = {
        "state": "pair_evidence_verified",
        "throughput_ratio": float(throughput),
        "ingress_p99": {
            "baseline_ns": float(p99["baseline"]),
            "candidate_ns": float(p99["candidate"]),
            "absolute_delta_ns": float(abs(p99["candidate"] - p99["baseline"])),
            "ratio": float(latency),
            "optimization_target_percent": target,
            "target_status": "target_met" if meets_target else "target_exceeded",
            "tracking_status": "not_required" if meets_target else "deviation_recorded",
        },
    }
    return summary, rates, p99


def verify_legacy_summary(report, summary, rates, p99, comparison):
    """Keep the original verdict truthful while making the current classification."""
    ratio = p99["candidate"] / p99["baseline"]
    legacy_terminal = ("PASSED" if ratio * 100 <= comparison["historical_zero_rules_ingress_p99_ratio_percent_maximum"]
                       else "THRESHOLD_FAILED")
    require(report["terminal"] == legacy_terminal
            and type(report["throughput_ratio"]) in (int, float)
            and type(report["ingress_p99_ratio"]) in (int, float)
            and report["throughput_ratio"] == summary["throughput_ratio"]
            and report["ingress_p99_ratio"] == summary["ingress_p99"]["ratio"]
            and all(report[f"{name}_medians"] == {"points_per_second": float(rates[name]),
                                                  "ingress_p99_ns": float(p99[name])} for name in ROUNDS),
            "Historical Modbus terminal or summary differs from the original paired observations")
    return legacy_terminal


def verify_pairs(index, registry, sources):
    """Verify raw throughput and ingress p99 for the fixed zero-rule workload."""
    names = {"baseline", "candidate", "source", "measurements", "workload"}
    index = read_receipt(inside(index))
    require(index["schema_version"] == 1 and set(index["files"]) == names,
            "Invalid fixed Modbus receipt index")
    paths = {name: verified_reference(entry) for name, entry in index["files"].items()}
    baseline, candidate, source, report, workload = (
        read_receipt(paths[name]) for name in ("baseline", "candidate", "source", "measurements", "workload")
    )
    require(report["scope"] == "dynamic_modbus_1000" and candidate["profile"] == baseline["profile"] == "release"
            and candidate["features"] == baseline["features"] == [FROZEN_OBSERVATION_FEATURE]
            and report["build_sha256"] == {name: digest(paths[name]) for name in ROUNDS}
            and report["observer_sha256"] == baseline["observer_sha256"] == candidate["observer_sha256"]
            and report["ui_tree"] == workload["baseline_ui_tree"] == candidate["ui_tree"],
            "Measured host identities differ from their paired workload")
    candidate_source(source, candidate, sources)
    for manifest in (baseline, candidate):
        artifacts(manifest)
    compiler = subprocess.check_output(["rustc", "-vV"], cwd=ROOT, timeout=15, text=True)
    require(compiler == workload["compiler"], "Fixed Modbus proof uses another compiler")
    observer = registry["observation"]
    topology = registry["workloads"]["zero_rules"]["baseline_topology"]
    require(all(workload[name] == topology[name] for name in ("points", "period_ms"))
            and all(workload[name] == observer[name] for name in ("warmup_seconds", "measurement_seconds")),
            "Fixed Modbus workload or its observation window changed")
    comparisons = registry["comparison"]
    pairs = report["pairs"]
    require(len(pairs) >= comparisons["minimum_pairs"], "Fixed Modbus proof has too few pairs")
    frames = {name: [] for name in ROUNDS}
    round_bindings = []
    manifests = {"baseline": baseline, "candidate": candidate}
    trace_digests = set()
    previous = None
    for number, pair in enumerate(pairs, 1):
        order = pair["order"]
        require(pair["pair"] == number and set(order) == set(pair["results"]) == ROUNDS
                and len(order) == 2 and order != previous,
                "Fixed Modbus pairs must have unique coordinates and alternating execution order")
        for name in order:
            frame, trace_digest, binding = one_round(pair["results"][name], f"p01-{number}-{name}",
                                                     observer, topology, paths[name], manifests[name])
            round_bindings.append(binding)
            require(trace_digest not in trace_digests, "Repeated fixed Modbus ingress trace")
            trace_digests.add(trace_digest)
            require(frame["accepted"] % topology["points"] == 0, "Modbus receipt contains a partial batch")
            frames[name].append(frame)
        previous = order
    require(all(len({binding[key] for binding in round_bindings}) == 1 for key in ("peer", "workbook")),
            "Fixed Modbus rounds do not share one independent peer and workbook")
    summary, rates, p99 = zero_rule_summary(frames, comparisons)
    historical = verify_legacy_summary(report, summary, rates, p99, comparisons)
    return {"scope": "dynamic_modbus_1000", "pairs": len(pairs), "candidate_source": source["main_source_sha256"],
            "throughput_ratio": summary["throughput_ratio"], "ingress_p99_ratio": summary["ingress_p99"]["ratio"],
            "zero_rules": summary, "historical_report_terminal": historical, "round_bindings": round_bindings,
            "report_sha256": digest(paths["measurements"])}
