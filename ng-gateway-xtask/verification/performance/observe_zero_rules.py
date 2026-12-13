#!/usr/bin/env python3.13
"""Rebuild the two original roles and observe interleaved zero-rule Modbus comparisons."""

import argparse
from contextvars import ContextVar
from fractions import Fraction
from itertools import chain
import json
import os
from pathlib import Path
import platform
import re
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory
import tomllib
from xml.sax.saxutils import escape
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_receipt import PROTOCOL_TESTS, build_events, input_paths, source_identity, toolchain, workspace_inputs
from check import ROOT, digest, require
from execution import MAXIMUM_LOG_BYTES, execute, ordered_measurement_end, save
from performance.reference_history import verify_frozen_product
from performance.ingress import ingress_samples
from performance.paired_receipt import (
    FROZEN_OBSERVATION_FEATURE, check_zero_rule_limits, inside, read_receipt, verified_executable, verified_reference,
)
from performance.stage_observer import baseline_sources, stage_baseline, cancellation_repair_patch

SHEET = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
DOCUMENT = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
RELATIONS = "http://schemas.openxmlformats.org/package/2006/relationships"
CONTENT = "http://schemas.openxmlformats.org/package/2006/content-types"
BENCHMARK = Path(__file__).resolve().with_name("admit-workbooks.mjs")
BENCHMARK_INPUTS = {BENCHMARK, *(BENCHMARK.with_name(name) for name in (
    "fanout-actor.mjs", "mapping-actor.mjs", "modbus-peer-relay.mjs", "modbus-scan-fence.mjs", "monitor-actor.mjs",
))}
REGISTRY = BENCHMARK.with_name("workloads.json")
LIFECYCLE_CANCELLATION_POLICY = BENCHMARK.with_name("lifecycle-zero-rule-cancellation.json")
SCOPE = "zero_rules"
DIRECTORY = "zero-rules"
RECEIPT = "zero-rules-receipt.json"
ZERO_REUSE_ENV = "NG_GATEWAY_CURRENT_ZERO_100000"
SCALES = (1000, 10_000, 100_000)
PEER_ENV = "NG_GATEWAY_MODBUS_REFERENCE_PEER"
VALIDATOR_ENV = "NG__GENERAL__ENGINEERING__VALIDATOR_PATH"
BUILD_TIMEOUT_SECONDS = 1800
ROUND_TIMEOUT_SECONDS = 180
REFERENCE_SHUTDOWN_POINTS = 10_000
REFERENCE_SHUTDOWN_KEY = "original_shutdown_remeasurement"
REFERENCE_SHUTDOWN_ERROR = 'Error: Owned Gateway failed to join: {"code":null,"signal":"SIGKILL"}'
COLLECTOR_COUNT = re.compile(r'^ng_gateway_southward_collect_cycle_seconds_count\{([^}]*)\}\s+([0-9]+)$')
CHANNEL_LABEL = re.compile(r'(?:^|,)channel_id="([0-9]+)"(?=,|$)')
RESULT_LABEL = re.compile(r'(?:^|,)result="(success|failed|timeout)"(?=,|$)')


def worksheet(rows):
    """Encode the deterministic test data as a native worksheet."""
    output = [f'<worksheet xmlns="{SHEET}"><sheetData>']
    for row, values in enumerate(rows, 1):
        output.append(f'<row r="{row}">')
        for column, value in enumerate(values):
            coordinate = f"{chr(ord('A') + column)}{row}"
            if isinstance(value, int):
                output.append(f'<c r="{coordinate}"><v>{value}</v></c>')
            else:
                output.append(f'<c r="{coordinate}" t="inlineStr"><is><t>{escape(value)}</t></is></c>')
        output.append("</row>")
    output.append("</sheetData></worksheet>")
    return "".join(output)


def workbook(path, channel, count, *, names=None):
    """Provide identical physical input bytes to both measurement roles."""
    require(names is None or count == 1, "A named workload fixture needs exactly one point")
    rows = []
    for point in range(count):
        device, address = divmod(point, 1000)
        device_name, point_key = names or (f"Modbus reference {channel}/{device + 1}", f"p{channel}-{device}-{address}")
        rows.append(
            [
                device_name,
                "libmodbus",
                device + 1,
                f"Register {address}",
                point_key,
                "Telemetry",
                "UInt16",
                "Read",
                "Read Holding Registers",
                address,
                1,
            ]
        )
    write_workbook(path, rows)


def write_workbook(path, rows):
    """Write the normal Modbus device and point import format from registered physical coordinates."""
    fields = ("Device Name", "Device Type", "Slave ID", "Name", "Key", "Type", "Data Type",
              "Access Mode", "Function Code", "Address", "Quantity")
    metadata = [
        ["key", "value"],
        ["driver_type", "modbus"],
        ["boot_contract", "boot"],
        ["entity", "device-points"],
        ["locale", "en-US"],
    ]
    files = {
        "[Content_Types].xml": f'<Types xmlns="{CONTENT}">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/xl/workbook.xml" '
        'ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
        '<Override PartName="/xl/worksheets/sheet1.xml" '
        'ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
        '<Override PartName="/xl/worksheets/sheet2.xml" '
        'ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
        "</Types>",
        "_rels/.rels": f'<Relationships xmlns="{RELATIONS}">'
        f'<Relationship Id="rId1" Type="{DOCUMENT}/officeDocument" Target="xl/workbook.xml"/>'
        "</Relationships>",
        "xl/workbook.xml": f'<workbook xmlns="{SHEET}" xmlns:r="{DOCUMENT}"><sheets>'
        '<sheet name="Device Points" sheetId="1" r:id="rId1"/>'
        '<sheet name="__meta__" sheetId="2" state="hidden" r:id="rId2"/>'
        "</sheets></workbook>",
        "xl/_rels/workbook.xml.rels": f'<Relationships xmlns="{RELATIONS}">'
        f'<Relationship Id="rId1" Type="{DOCUMENT}/worksheet" Target="worksheets/sheet1.xml"/>'
        f'<Relationship Id="rId2" Type="{DOCUMENT}/worksheet" Target="worksheets/sheet2.xml"/>'
        "</Relationships>",
        "xl/worksheets/sheet1.xml": worksheet(chain((fields,), rows)),
        "xl/worksheets/sheet2.xml": worksheet(metadata),
    }
    with ZipFile(path, "x", ZIP_DEFLATED) as archive:
        for name, original in files.items():
            archive.writestr(ZipInfo(name), original, compress_type=ZIP_DEFLATED)


MODBUS_IMAGE = ("ng-driver-modbus", "ng-gateway-southward/modbus", "ng_driver_modbus")
INSTALLED_CONTRACT = "installed-v2"


def installed_role(role):
    """Select the installed management and observation contract for the current host."""
    return {"gateway_contract": INSTALLED_CONTRACT} if role == "candidate" else {}


def selection_contract(selection):
    """Read the selected Gateway API independently from its comparison role."""
    contract = selection.get("gateway_contract")
    require(contract is None or contract == INSTALLED_CONTRACT, "Unknown Gateway measurement contract")
    return {"gateway_contract": contract} if contract else {}


def observed_products(events, checkout, images):
    """Select non-test binaries from the approved Cargo manifests and library targets."""
    products = {}
    configurations = {}
    for product in build_events(events):
        if product["reason"] != "compiler-artifact" or product["profile"]["test"]:
            continue
        target = product["target"]["name"]
        manifest = Path(product["manifest_path"])
        if target == "ng-gateway-bin" and manifest == checkout / "ng-gateway-bin/Cargo.toml":
            products["host"] = Path(product["executable"])
            configurations["host"] = {"features": product["features"], "profile": product["profile"]}
        elif "cdylib" in product["target"]["crate_types"]:
            for role, (_, package, library) in images.items():
                if target == library and manifest == checkout / package / "Cargo.toml":
                    (products[role],) = [
                        Path(file) for file in product["filenames"] if Path(file).suffix in {".so", ".dylib"}
                    ]
                    configurations[role] = {"features": product["features"], "profile": product["profile"]}
    require(set(products) == {"host", *images}, "The Release build omitted the Gateway or a requested image")
    return products, configurations


def measured_environment(environment):
    """Keep instrumented compilation out of the production artifact directory."""
    env = dict(environment)
    require("CARGO_ENCODED_RUSTFLAGS" not in env, "Use RUSTFLAGS for the controlled measurement build")
    env["RUSTFLAGS"] = (env.get("RUSTFLAGS", "") + " --cfg ng_measurement").strip()
    return env


def observed_build_command(images, features, measured=False):
    """Use the same Cargo profile for every requested dynamic role."""
    return [
        "cargo",
        "build",
        "--locked",
        *(["--profile", "measurement"] if measured else ["--release"]),
        "-p",
        "ng-gateway-bin",
        *(argument for package, _, _ in images.values() for argument in ("-p", package)),
        *(("--features", ",".join(features)) if features else ()),
        "--message-format=json-render-diagnostics",
    ]


# Each suite worker owns this scratch until the last qualified workload finishes.
BASELINE_INTERMEDIATES = ContextVar("baseline_intermediates", default=None)


def baseline_intermediates(work):
    """Resolve the one compiler scratch selected by this measurement owner."""
    return BASELINE_INTERMEDIATES.get() or work.parent / "baseline-build-cache"


def verify_baseline_storage(work, terminal):
    """Bind a replay to the same selected compiler cache, including the suite-wide cache."""
    actual = terminal.get("cargo_build_dir")
    if BASELINE_INTERMEDIATES.get() is not None or actual is not None:
        require(actual == str(baseline_intermediates(work)), "The comparison used a different baseline intermediate directory")


def baseline_build_environment(work, environment):
    """Reuse Cargo intermediates across workloads while each case pins its own outputs."""
    return {**environment, "CARGO_TARGET_DIR": str(work / "baseline-target"),
            "CARGO_BUILD_BUILD_DIR": str(baseline_intermediates(work))}


def build(directory, checkout, environment, *, features, additional_images=None, instrument=True):
    """Select and pin the host and requested dynamic images from one Cargo build."""
    require(not features or checkout.resolve() != ROOT, "Current workload builds require ordinary Release")
    directory.mkdir()
    build_target = Path(environment["CARGO_TARGET_DIR"])
    events = directory / "cargo.jsonl"
    images = {"image": MODBUS_IMAGE, **(additional_images or {})}
    measured = checkout == ROOT and instrument
    if measured:
        environment = measured_environment(environment)
    terminal = execute(observed_build_command(images, features, measured), directory, build_target,
                       BUILD_TIMEOUT_SECONDS, cwd=checkout,
                       environment=environment, log_name=events.name, separate_stderr=True)
    if build_cache := environment.get("CARGO_BUILD_BUILD_DIR"):
        terminal["cargo_build_dir"] = build_cache
    if terminal["state"] != "PASSED":
        save(directory / "terminal.json", terminal)
        excerpts = Path(terminal["stderr"]["path"]).read_text(errors="replace").splitlines()[-10:]
        print("\n".join(excerpts), file=sys.stderr)
    require(terminal["state"] == "PASSED", f"The observed Release build ended {terminal['state']}")
    products, configurations = observed_products(events, checkout, images)
    receipts, selected = {}, {}
    for role, original in products.items():
        require(
            build_target / ("measurement" if measured else "release") in original.parents and original.resolve() == original,
            f"Unexpected Release artifact path {original}",
        )
        local = directory / original.name
        os.link(original, local)
        receipts[role] = {"path": str(local), "sha256": digest(local)}
        require(original.samefile(local), f"Cargo replaced its {role} output while it was being pinned")
        selected[role] = build_selection(original, local, receipts[role])
    save(directory / "terminal.json", {**terminal, "selected_products": selected})
    return receipts, configurations


def build_selection(original, pinned, receipt):
    """Identify the original Cargo output and its privately pinned hard link."""
    stat = pinned.stat()
    return {**receipt, "cargo_path": str(original), "device": stat.st_dev, "inode": stat.st_ino}


def verify_build(directory, checkout, target, features, images, products, *, instrument=True):
    """Replay the terminal selection without rereading Cargo's mutable top-level aliases."""
    measured = checkout == ROOT and instrument
    terminal = read_receipt(directory / "terminal.json")
    events = directory / "cargo.jsonl"
    if checkout != ROOT:
        verify_baseline_storage(target.parent, terminal)
    require(terminal["state"] == "PASSED" and type(terminal["exit_code"]) is int and terminal["exit_code"] == 0
            and terminal["argv"] == observed_build_command(images, features, measured)
            and terminal["cwd"] == str(checkout) and terminal["target"] == str(target)
            and verified_reference(terminal["log"]) == events
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                   "unretired_group_members_after_leader_exit")),
            "The comparison needs this role's actual successful Cargo build")
    verified_reference(terminal["stderr"])
    actual, configurations = observed_products(events, checkout, images)
    require(set(actual) == products.keys() == terminal["selected_products"].keys(),
            "The comparison omitted a selected Cargo product")
    for role, original in actual.items():
        pinned = verified_reference(products[role])
        require(target / ("measurement" if measured else "release") in original.parents and original.resolve() == original
                and pinned == directory / original.name
                and terminal["selected_products"][role] == build_selection(original, pinned, products[role]),
                f"The comparison used a different pinned Cargo {role} output")
    return configurations


def collector_counts(path, channels):
    """Read registered collection cycle counts for the exact admitted channels."""
    expected = {(channel, state) for channel in channels for state in ("success", "failed", "timeout")}
    result = {}
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, f"Collector metrics exceed their size limit: {path}")
    with path.open() as stream:
        for line in stream:
            if not (metric := COLLECTOR_COUNT.fullmatch(line.rstrip("\n"))):
                continue
            channel = CHANNEL_LABEL.search(metric[1])
            state = RESULT_LABEL.search(metric[1])
            if channel and state:
                key = (int(channel[1]), state[1])
                if key in expected:
                    require(key not in result, f"Duplicate collection cycle series in {path}: {key}")
                    result[key] = int(metric[2])
    require(result.keys() == expected, f"Missing collection cycle series in {path}: {expected - result.keys()}")
    return result


def collector_window(output, channels, *, original_collector_failure=False):
    """Recompute original collector counters, including an authenticated failed reference window."""
    paths = {side: output / f"{side}.prom" for side in ("start", "end")}
    start, end = (collector_counts(paths[side], channels) for side in paths)
    deltas = {key: value - start[key] for key, value in end.items()}
    if original_collector_failure:
        require(all(count > 0 if key[1] == "success" else count >= 0 for key, count in deltas.items())
                and any(count > 0 for key, count in deltas.items() if key[1] != "success"),
                "The original input did not contain a measured collector failure or timeout")
    else:
        require(all(count > 0 if key[1] == "success" else count == 0 for key, count in deltas.items()),
                f"The measured collectors failed, timed out, stalled, or reset: {deltas}")
    counts = {state: sum(deltas[channel, state] for channel in channels)
              for state in ("success", "failed", "timeout")}
    return {**counts, "scrapes_sha256": {side: digest(path) for side, path in paths.items()}}


def collect(work, role, coordinates, observation):
    """Run the actual registered workload and summarize the observed window."""
    plan = work / f"{role}.json"
    output = work / role
    plan.write_text(json.dumps({"role": role, **coordinates}))
    observed = execute(
        ["node", str(BENCHMARK), str(plan), str(output)],
        work, ROOT / "target", ROUND_TIMEOUT_SECONDS,
        separate_stderr=True, log_name=f"{role}.stdout",
        environment={**os.environ, "TMPDIR": str(work)},
    )
    save(work / f"{role}-terminal.json", observed)
    if observed["state"] != "PASSED":
        log = output / "gateway.log"
        if log.is_file():
            with log.open("rb") as stream:
                stream.seek(max(0, log.stat().st_size - 32768))
                print("\n".join(stream.read().decode(errors="replace").splitlines()[-12:]), file=sys.stderr)
        diagnostics = Path(observed["stderr"]["path"]).read_text(errors="replace")
        failure = next((line for line in diagnostics.splitlines()
                        if line.startswith(("Error: ", "TypeError: ", "RangeError: "))), "")
        raise ValueError(f"The {role} run ended {observed['state']} (exit {observed['exit_code']}). {failure}".strip())
    return read_run(work, role, coordinates, observation)


def read_run(work, role, coordinates, observation, *, benchmark=BENCHMARK, original_collector_failure=False):
    """Replay the original terminal and a complete aligned Modbus collection window."""
    if original_collector_failure:
        dirty = coordinates.get("dirty", {})
        require(role == "baseline" and (coordinates["points"], dirty.get("scope"), dirty.get("changed")) ==
                (1000, "fixed_dirty", 100), "Collector-failure evidence belongs to the original 1,000/100 reference")
    plan, output = work / f"{role}.json", work / role
    observed = read_receipt(work / f"{role}-terminal.json")
    require(observed["state"] == "PASSED" and type(observed["exit_code"]) is int and observed["exit_code"] == 0
            and observed["argv"] == ["node", str(benchmark), str(plan), str(output)]
            and observed["cwd"] == str(ROOT) and observed["target"] == str(ROOT / "target")
            and verified_reference(observed["log"]) == work / f"{role}.stdout"
            and not any(observed[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                  "unretired_group_members_after_leader_exit"))
            and read_receipt(plan) == {"role": role, **coordinates},
            f"The {role} run lacks the original successful collection terminal")
    verified_reference(observed["stderr"])
    state = read_receipt(output / "report.json")
    trace = output / "ingress.tsv"
    dirty = coordinates.get("dirty")
    scope = (dirty["scope"] + "_observation" if dirty else
             "native_abi_observation" if coordinates.get("native_abi") is True else "zero_rule_observation")
    configured_artifacts = [coordinates[key] for key in ("host", "image", "peer", "validator")] + coordinates["channels"]
    if dirty:
        configured_artifacts.append(dirty["image"])
    require(
        state["state"] == "PASSED" and state["scope"] == scope
        and state["ingress_sha256"] == digest(trace) and state["role"] == role
        and state["configuration_sha256"] == digest(output / "gateway.toml")
        and state["points"] == coordinates["points"] and state["source_sha256"] == coordinates["source_sha256"]
        and state["artifacts"] == configured_artifacts,
        f"Invalid {role} observation output",
    )
    frame = ingress_samples(trace, observation)
    require(frame["failed"] == 0, f"The {role} window includes a failed observation")
    require(frame.get("committed_batch_ids"), f"The {role} ingress trace omitted actual batch identities")
    require({"allocated_bytes", "coverage_checks", "coverage_dispositions", "point_key_copy_bytes"} <= frame.keys(),
            f"The {role} ingress trace omitted actual resource counters")
    channel_ids = {item["id"] for item in state["channels"]}
    require(len(channel_ids) == len(coordinates["channels"]),
            f"The {role} window does not have the registered number of distinct channels")
    actual_topology = read_receipt(output / "sqlite-readback.json")
    require(len(actual_topology) == len(channel_ids) and
            {row["channel_id"] for row in actual_topology} == channel_ids
            and sum(row["points"] for row in actual_topology) == coordinates["points"]
            and all(row["points"] in {item["point_rows"] for item in coordinates["channels"]}
                    and row["devices"] == row["points"] // 1000 for row in actual_topology),
            f"The {role} workload used a different persisted physical topology")
    collector = collector_window(output, channel_ids, original_collector_failure=original_collector_failure)
    resources = json.loads((output / "process-resources.json").read_bytes())
    start, end = (resources[key] for key in ("start", "end"))
    require(int(end["monotonic_ns"]) > int(start["monotonic_ns"])
            and end["cpu_time_ns"] >= start["cpu_time_ns"]
            and all(snapshot[key] > 0 for snapshot in (start, end)
                    for key in ("rss_bytes", "threads", "open_file_descriptors")),
            f"Incomplete {role} resource observations")
    resident = json.loads((output / "resident-owners.json").read_bytes())
    for owner in ("native", "retained"):
        start_owner, end_owner = (resident[key][owner] for key in ("start", "end"))
        require(start_owner["ownerId"] == end_owner["ownerId"]
                and start_owner["policyRevision"] == end_owner["policyRevision"]
                and start_owner["accepting"] is end_owner["accepting"] is True,
                f"The original {role} {owner} resource owner changed during measurement")
    require(all(int(sample["native"]["images"]["used"]) > 0 and int(sample["native"]["bytes"]["used"]) > 0
                and int(sample["native"]["loads"]["used"]) >= 0 and int(sample["retained"]["stagingUsedBytes"]) >= 0
                for sample in resident.values()) and int(resident["end"]["retained"]["retained"]["used"]) > 0,
            f"The original {role} image and retained sample charges were not observed")
    retirement = json.loads((output / "process-retirement.json").read_bytes())
    require(retirement["gateway"] == {"code": 0, "signal": None}
            and len(retirement["peers"]) == len(coordinates["channels"]), f"The {role} workload has unretired owners")
    peer_reads = []
    for peer in retirement["peers"]:
        raw = output / (peer["peer"] + ".jsonl")
        require(raw.is_file() and raw.parent == output and peer["signal"] == "SIGTERM" and peer["drain"] is True,
                "Invalid retired Modbus peer")
        require(raw.stat().st_size <= MAXIMUM_LOG_BYTES, "Modbus peer trace exceeds its size limit")
        with raw.open("rb") as stream:
            first = stream.readline()
            require(first, "Empty independent Modbus peer trace")
            ready = json.loads(first)
            latest = None
            for line in stream:
                latest = line
        require(latest and ready["mode"] == "tcp" and ready["library"] == "3.2.0", "Missing independent Modbus trace")
        stopped = json.loads(latest)
        require(stopped.get("active") == 0 and stopped.get("reads", 0) > 0 and stopped.get("writes") == 0,
                "The independent Modbus peer did not retire after real read-only traffic")
        peer_reads.append({"reads": stopped["reads"], "trace_sha256": digest(raw)})
    return {"state": "FAILED" if original_collector_failure else "OBSERVED",
            "ingress": frame, "ingress_sha256": state["ingress_sha256"],
            "configuration_sha256": state["configuration_sha256"],
            "runner_seconds": observed["elapsed_seconds"], "collectors": collector,
            "process": resources, "resident_owners": resident, "real_modbus_reads": peer_reads}


def artifact(path):
    path = path.resolve(strict=True)
    return {"path": str(path), "sha256": digest(path)}


def scale_coordinates(work, points, policy, peer, validator, *, replay):
    """Build or reopen the identical physical workload for every product in the comparison."""
    per_channel = 1000 if points == 1000 else 10_000
    channels = []
    for channel in range(1, points // per_channel + 1):
        path = work / f"channel-{channel}.xlsx"
        if not replay:
            workbook(path, channel, per_channel)
        channels.append({"channel": channel, "point_rows": per_channel, **artifact(path)})
    observation = policy["observation"]
    return {
        "points": points,
        "period_ms": policy["workloads"]["zero_rules"]["baseline_topology"]["period_ms"],
        "peer": peer,
        "validator": validator,
        "channels": channels,
        "align_peer_start": True,
        "runtime_storage_bytes": 512 * 1024 * 1024,
        "observation": {key: observation[key] for key in ("warmup_seconds", "measurement_seconds")},
    }


def original_shutdown_failure(work, coordinates, benchmark):
    """Authenticate an original reference shutdown failure after a real completed measurement window."""
    terminal_path = work / "baseline-terminal.json"
    terminal = read_receipt(terminal_path)
    plan = work / "baseline.json"
    output = work / "baseline"
    require(len(coordinates["channels"]) == 1 and coordinates["points"] == REFERENCE_SHUTDOWN_POINTS
            and "dirty" not in coordinates and coordinates.get("native_abi") is not True,
            "The reference shutdown decision belongs to the registered zero-rule scale")
    require(terminal["state"] == "FAILED" and type(terminal["exit_code"]) is int and terminal["exit_code"] == 1
            and terminal["argv"] == ["node", str(benchmark), str(plan), str(output)]
            and terminal["cwd"] == str(ROOT) and terminal["target"] == str(ROOT / "target")
            and not any(terminal[key] for key in ("environment_stop", "external_signal", "runner_error",
                                                  "unretired_group_members_after_leader_exit"))
            and verified_reference(terminal["log"]) == work / "baseline.stdout"
            and read_receipt(plan) == {"role": "baseline", **coordinates},
            "The failed original role did not run the pinned physical input")
    stderr = verified_reference(terminal["stderr"])
    require(stderr == work / "baseline.stderr" and stderr.stat().st_size <= MAXIMUM_LOG_BYTES
            and REFERENCE_SHUTDOWN_ERROR in stderr.read_text().splitlines(),
            "The original role lacks the shutdown failure diagnostic")
    process_path = output / "process-retirement.json"
    process = read_receipt(process_path)
    require(process["gateway"] == {"code": None, "signal": "SIGKILL"}
            and process["peers"] == [{"peer": "channel-1-peer", "code": None, "signal": "SIGTERM", "drain": None}],
            "The original role was not retired by the controlled teardown")
    applied_path = output / "channel-1-applied.json"
    applied = read_receipt(applied_path)
    current = applied["current"]
    require(len(applied["actual_devices"]) == 10 and current["state"] == "active"
            and current["appliedRevision"] == current["desiredRevision"]
            and applied["workbook_sha256"] == coordinates["channels"][0]["sha256"],
            "The failed original role did not admit the registered topology")
    # Check the actual successful active collection window even though shutdown
    # prevented the original Gateway from flushing the scoreable ingress trace.
    counters = collector_window(output, {applied["id"]})
    peer = output / "channel-1-peer.jsonl"
    require(peer.stat().st_size <= MAXIMUM_LOG_BYTES, "Original field output exceeds the trace bound")
    with peer.open("rb") as stream:
        startup = json.loads(stream.readline())
        reads = 0
        for line in stream:
            frame = json.loads(line)
            if "function" in frame:
                require(frame["function"] == 3 and frame["reads"] == reads + 1 and frame["writes"] == 0,
                        "Original reference field data differs from its read-only sequence")
                reads += 1
    require(startup["mode"] == "tcp" and startup["library"] == "3.2.0" and reads > 0,
            "No independent field workload preceded the shutdown failure")
    return {"state": "FAILED", "exit_code": 1, "detail": REFERENCE_SHUTDOWN_ERROR, "collectors": counters,
            "real_modbus_reads": reads, "observations_sha256": {
                path.name: digest(path) for path in (terminal_path, stderr, plan, process_path, applied_path, peer)
            }}


def measure_scale(work, points, pair_count, policy, roles, peer, validator, *, replay=False, resume=False,
                  benchmark=BENCHMARK, rejected_at=None):
    """Measure the two already built roles on one registered input size."""
    if not replay and not resume:
        work.mkdir()
    common = scale_coordinates(work, points, policy, peer, validator, replay=replay or resume)
    channels = common["channels"]
    observation = policy["observation"]
    pairs = []
    trace_digests = set()
    previous_end = None
    if rejected_at is not None:
        require(replay and not resume and type(rejected_at) is int and 1 <= rejected_at <= pair_count,
                "Invalid rejected zero-rule cohort boundary")
    for number in range(1, (rejected_at or pair_count) + 1):
        order = list(roles) if number % 2 else list(reversed(roles))
        folder = work / f"pair-{number}"
        if not replay:
            folder.mkdir(exist_ok=resume)
        measured = {}
        for role in order:
            try:
                original = folder / f"{role}-terminal.json"
                coordinates = {**common, **roles[role]}
                if replay and rejected_at is not None:
                    previous_end = ordered_measurement_end(read_receipt(original), previous_end)
                if number == rejected_at and role == "baseline":
                    measured[role] = original_shutdown_failure(folder, coordinates, benchmark)
                    continue
                if replay or resume and original.exists():
                    result = read_run(folder, role, coordinates, observation, benchmark=benchmark)
                else:
                    result = collect(folder, role, coordinates, observation)
                digest_value = result["ingress_sha256"]
                require(digest_value not in trace_digests, "The raw ingress trace repeated within the measured input size")
                trace_digests.add(digest_value)
                measured[role] = result
            except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
                if replay:
                    raise
                failure = {"state": "FAILED", "detail": str(error).replace(str(folder) + "/", "")}
                trace = folder / role / "ingress.tsv"
                if trace.is_file():
                    try:
                        failure.update(ingress=ingress_samples(trace, observation), ingress_sha256=digest(trace))
                    except ValueError as invalid:
                        failure["ingress_error"] = str(invalid)
                measured[role] = failure
        pairs.append({"pair": number, "order": order, "measured": measured})
        if not replay and any(run["state"] != "OBSERVED" for run in measured.values()):
            break
    pairs_with_results = [row for row in pairs if all(run["state"] == "OBSERVED" for run in row["measured"].values())]
    matching_pairs = []
    for row in pairs_with_results:
        thermal = [run["process"][edge]["thermal_state"]
                   for run in row["measured"].values() for edge in ("start", "end")]
        row["matching_thermal_observations"] = (len(set(thermal)) == 1 if all(thermal) else None)
        if row["matching_thermal_observations"] is True:
            matching_pairs.append(row)
    summary = {}
    comparison = {}
    if pairs_with_results:
        frames = {role: [row["measured"][role]["ingress"] for row in (matching_pairs or pairs_with_results)]
                  for role in roles}
        rates = {role: median(Fraction(run["accepted"] * 10**9, run["duration_ns"]) for run in rows)
                 for role, rows in frames.items()}
        latency = {role: median(Fraction(run["p99_ns"]) for run in rows) for role, rows in frames.items()}
        require(all(value > 0 for value in (*rates.values(), *latency.values())),
                "Zero-rule observations have no measurable throughput or ingress p99")
        summary = {
            role: {
                "median_points_per_second": float(rates[role]),
                "median_ingress_p99_ns": float(latency[role]),
            }
            for role in frames
        }
        throughput_ratio = rates["candidate"] / rates["baseline"]
        latency_ratio = latency["candidate"] / latency["baseline"]
        limits = policy["comparison"]
        minimum = limits["throughput_retained_percent_minimum"]
        target = limits["zero_rules_ingress_p99_optimization_target_percent"]
        complete = len(matching_pairs) >= limits["minimum_pairs"]
        comparison = {
            "throughput_ratio": float(throughput_ratio), "ingress_p99_ratio": float(latency_ratio),
            "ingress_p99_delta_ns": float(latency["candidate"] - latency["baseline"]),
            "meets_minimum_throughput": throughput_ratio * 100 >= minimum if complete else None,
            "meets_ingress_p99_target": latency_ratio * 100 <= target if complete else None,
        }
    return {
        "points": points,
        "workbook_sha256": [row["sha256"] for row in channels],
        "pairs": pairs,
        "pair_medians": summary,
        "observed_pairs": len(pairs_with_results),
        "thermally_matched_pairs": len(matching_pairs),
        "comparison": comparison,
    }


def release_profile(checkout):
    """Normalize Cargo's equivalent boolean and named Release settings."""
    profile = tomllib.loads((checkout / "Cargo.toml").read_text())["profile"]["release"]
    for name, enabled in (("lto", "fat"), ("strip", "symbols")):
        if profile.get(name) is True:
            profile[name] = enabled
    return profile


def observer_inputs(policy, *, suite="foundation"):
    """Bind the aligned physical observer, compiler and fixture used by all registered scales."""
    return input_paths() | ({LIFECYCLE_CANCELLATION_POLICY} if suite == "lifecycle" else set()) | {
        Path(__file__).resolve(), *BENCHMARK_INPUTS, REGISTRY, BENCHMARK.with_name("ingress.py"),
        BENCHMARK.with_name("stage_observer.py"), PROTOCOL_TESTS / "fixtures/peers/modbus_tcp.c",
        ROOT / policy["baseline_reference"]["observer_sources"][SCOPE],
        cancellation_repair_patch(policy),
    }


def registered_scales(policy):
    limits = policy["comparison"]
    check_zero_rule_limits(limits)
    require(limits["execution_order"] == ["baseline,candidate", "candidate,baseline"]
            and limits["keep_failed_pairs"] is True, "Invalid zero-rule pair order or failure retention policy")
    fixture = policy["workloads"][SCOPE]
    requested = (fixture["baseline_topology"]["points"], *fixture["additional_load_points"])
    require(requested == SCALES, "The requested Modbus sizes differ from the approved workload")
    return requested


def selected_scales(policy, points):
    """Select registered coordinates while preserving their actual order."""
    registered = registered_scales(policy)
    if points is None:
        return registered
    selected = (points,) if type(points) is int else tuple(points)
    require(selected and selected == tuple(count for count in registered if count in selected),
            "Invalid zero-rule comparison selection")
    return selected


def lifecycle_cancellation_policy(policy, suite):
    """Select the separately versioned lifecycle-only 10,000-point exception."""
    require(suite in {"foundation", "lifecycle", "collection", "delivery"}, "Unknown zero-rule performance suite")
    if suite != "lifecycle":
        return None
    recipe = read_receipt(LIFECYCLE_CANCELLATION_POLICY)
    require(isinstance(recipe, dict), "Missing lifecycle-only zero-rule cancellation policy")
    cohorts = recipe.get("original_cohorts")
    counts = {"foundation-cancellation-evaluation": (5, 5), "lifecycle-registered-preflight": (4, 1)}
    require(recipe.keys() == {"id", "points", "reference_statistic", "original_cohorts"}
            and recipe["id"] == "lifecycle-zero-rules-10000-cancellation-v2"
            and type(recipe["points"]) is int and recipe["points"] == 10_000
            and recipe["reference_statistic"] == "maximum_of_original_cohort_medians"
            and isinstance(cohorts, dict) and cohorts.keys() == counts.keys(),
            "Invalid lifecycle-only zero-rule cancellation policy")
    for name, (rate_count, hash_count) in counts.items():
        row = cohorts[name]
        require(isinstance(row, dict)
                and row.keys() == {"scheduled_pairs", "original_points_per_second", "receipt_sha256"}
                and type(row["scheduled_pairs"]) is int and row["scheduled_pairs"] == 5,
                "Invalid lifecycle original reference cohort")
        rates, digests = row["original_points_per_second"], row["receipt_sha256"]
        require(isinstance(rates, list) and len(rates) == rate_count
                and all(type(rate) is int and rate > 0 for rate in rates)
                and isinstance(digests, list) and len(digests) == hash_count
                and all(isinstance(stamp, str) and len(stamp) == 64
                        and all(c in "0123456789abcdef" for c in stamp) for stamp in digests)
                and len(set(digests)) == len(digests),
                "Invalid lifecycle original reference windows or source hashes")
    return {**recipe, "patch_sha256": policy["baseline_reference"]["zero_rules_cancellation_repair"]["sha256"]}


def check_zero_method(index, policy, suite, *, archived=False):
    """Reject a downgraded or substituted method at the reader's suite boundary."""
    method = lifecycle_cancellation_policy(policy, suite)
    expected_schema = 2 if archived else (5 if method else 3)
    require(index.get("schema_version") == expected_schema
            and (not archived or method is None)
            and (index.get("baseline_method") == method if method else "baseline_method" not in index),
            "Zero-rule receipt used an unregistered baseline method")


def baseline_role(policy, points, *, suite="foundation"):
    """Select the existing repair only at the suite's registered coordinates."""
    method = lifecycle_cancellation_policy(policy, suite)
    repair = policy["baseline_reference"]["zero_rules_cancellation_repair"]
    return "baseline-repaired" if points in repair["points"] or (method and points == method["points"]) else "baseline"


def lifecycle_original_rate_guard(scale, policy, method):
    """Never qualify only because the repaired denominator is slower."""
    limits = policy["comparison"]
    matched = [row for row in scale["pairs"] if row.get("matching_thermal_observations") is True]
    centers = {name: median(Fraction(rate) for rate in cohort["original_points_per_second"])
               for name, cohort in method["original_cohorts"].items()}
    reference = max(centers.values())
    floor = reference * Fraction(limits["throughput_retained_percent_minimum"], 100)
    result = {"original_cohort_medians_points_per_second": {k: float(v) for k, v in centers.items()},
              "reference_points_per_second": float(reference),
              "minimum_candidate_points_per_second": float(floor), "meets_minimum": None}
    if len(matched) >= limits["minimum_pairs"]:
        samples = [row["measured"]["candidate"]["ingress"] for row in matched]
        candidate = median(Fraction(r["accepted"] * 10**9, r["duration_ns"]) for r in samples)
        result["meets_minimum"] = candidate >= floor
        scale["comparison"]["meets_minimum_throughput"] = (
            scale["comparison"]["meets_minimum_throughput"] is True and result["meets_minimum"]
        )
    scale["original_rate_guard"] = result


def summary(index, policy, scales):
    """Summarize exactly the original reference and current compiled roles and each scaled run."""
    limits = policy["comparison"]
    acceptable = [scale for scale in scales if scale["comparison"].get("meets_minimum_throughput") is True]
    return {
        **({"baseline_method": index["baseline_method"]} if "baseline_method" in index else {}),
        "scope": SCOPE, "baseline_commit": index["baseline_commit"],
        "baseline_source_sha256": index["baseline_git_source_sha256"],
        "candidate_source_sha256": index["source_sha256"]["candidate"],
        "compiler": index["compiler"], "machine": index["machine"], "profile": policy["host_profile"],
        "features": [] if index["schema_version"] >= 3 else [FROZEN_OBSERVATION_FEATURE], "scales": scales,
        "peer_sha256": index["peer"]["sha256"], "validator_sha256": index["validator"]["sha256"],
        "cargo_events_sha256": index["cargo_events_sha256"],
        "roles": {name: {"source_sha256": index["source_sha256"][name],
                         **{key + "_sha256": role[key]["sha256"] for key in ("host", "image")}}
                  for name, role in index["products"].items()},
        "formal_pairs": sum(scale["thermally_matched_pairs"] for scale in acceptable),
        "complete": (tuple(scale["points"] for scale in scales) == registered_scales(policy)
                     and len(acceptable) == len(scales)
                     and all(scale["thermally_matched_pairs"] >= limits["minimum_pairs"] for scale in scales)),
    }


def authenticated_retry_pair(work, scale, policy, baseline, peer, validator, benchmark):
    """Only a proven failed frozen reference with a valid candidate admits a fresh cohort."""
    failed = scale["pairs"][-1]
    if failed["measured"]["baseline"]["state"] != "FAILED" or failed["measured"]["candidate"]["state"] != "OBSERVED":
        return None
    common = scale_coordinates(work, scale["points"], policy, peer, validator, replay=True)
    try:
        original_shutdown_failure(work / f"pair-{failed['pair']}", {**common, **baseline}, benchmark)
    except (KeyError, OSError, TypeError, ValueError):
        return None
    return failed["pair"]


def prove_remeasurement_order(original, rejected, fresh, scale):
    """Require the original failed cohort to have retired before any of the new measurements."""
    end = None
    for base, rows in ((original, rejected["pairs"]), (fresh, scale["pairs"])):
        for pair in rows:
            for role in pair["order"]:
                path = base / f"pair-{pair['pair']}" / f"{role}-terminal.json"
                end = ordered_measurement_end(read_receipt(path), end)


def compare_scales(work, policy, index, *, replay, benchmark=BENCHMARK, suite="foundation"):
    method = lifecycle_cancellation_policy(policy, suite)
    retry = index.get(REFERENCE_SHUTDOWN_KEY)
    original_reference = (index["schema_version"] >= 3 and suite in {"foundation", "collection", "delivery"}
                          and index["pairs"] >= policy["comparison"]["minimum_pairs"]
                          and REFERENCE_SHUTDOWN_POINTS in index["scales"]
                          and baseline_role(policy, REFERENCE_SHUTDOWN_POINTS, suite=suite) == "baseline")
    require(retry is None or (replay and original_reference and type(retry) is int and 1 <= retry <= index["pairs"]),
            "The zero-rule receipt substituted or exceeded the original shutdown remeasurement")
    scales = []
    for points in index["scales"]:
        baseline = baseline_role(policy, points, suite=suite)
        actual = {"baseline": baseline, "candidate": "candidate"}
        roles = {
            role: {
                **index["products"][name],
                "source_sha256": index["source_sha256"][name],
                **(installed_role(name) if index["schema_version"] >= 3 else {}),
            }
            for role, name in actual.items()
        }
        directory = work / f"points-{points}"
        eligible = original_reference and points == REFERENCE_SHUTDOWN_POINTS
        rejected_at = retry if eligible else None
        scale = measure_scale(directory, points, index["pairs"], policy, roles, index["peer"], index["validator"],
                              replay=replay, benchmark=benchmark, rejected_at=rejected_at)
        if eligible and not replay:
            rejected_at = authenticated_retry_pair(directory, scale, policy, roles["baseline"],
                                                    index["peer"], index["validator"], benchmark)
        if rejected_at is not None:
            rejected = (scale if replay else measure_scale(
                directory, points, index["pairs"], policy, roles, index["peer"], index["validator"],
                replay=True, benchmark=benchmark, rejected_at=rejected_at))
            require(rejected["pairs"][-1]["measured"]["baseline"]["state"] == "FAILED"
                    and rejected["pairs"][-1]["measured"]["candidate"]["state"] == "OBSERVED",
                    "The original shutdown outcome is missing from the remeasurement receipt")
            if not replay:
                index[REFERENCE_SHUTDOWN_KEY] = rejected_at
            fresh = work / f"points-{points}-remeasurement"
            scale = measure_scale(fresh, points, index["pairs"], policy, roles, index["peer"], index["validator"],
                                  replay=replay, benchmark=benchmark)
            require(scale["workbook_sha256"] == rejected["workbook_sha256"],
                    "The replacement cohort changed its registered physical workbook")
            prove_remeasurement_order(directory, rejected, fresh, scale)
            scale["rejected_reference_shutdown"] = {
                "failed_pair": rejected_at, "original_observed_pairs": rejected["observed_pairs"],
                "observed_pair_medians": rejected["pair_medians"],
                "pairs": [{"pair": pair["pair"], "order": pair["order"], "roles": {
                    role: ({key: observation[key] for key in ("state", "ingress_sha256")}
                           if observation["state"] == "OBSERVED" else observation)
                    for role, observation in pair["measured"].items()
                }} for pair in rejected["pairs"]],
            }
        if method and points == method["points"]:
            lifecycle_original_rate_guard(scale, policy, method)
        scales.append({**scale, "baseline_role": baseline, "baseline_observed_source_sha256": roles["baseline"]["source_sha256"]})
    traces = [run["ingress_sha256"] for scope in scales for pair in scope["pairs"]
              for run in pair["measured"].values() if run["state"] == "OBSERVED"]
    traces.extend(run["ingress_sha256"] for scope in scales
                  for pair in scope.get("rejected_reference_shutdown", {}).get("pairs", [])
                  for run in pair["roles"].values() if run["state"] == "OBSERVED")
    allowed_folders = ({work / f"points-{REFERENCE_SHUTDOWN_POINTS}-remeasurement"}
                       if REFERENCE_SHUTDOWN_KEY in index else set())
    require(set(work.glob("points-*-remeasurement")) == allowed_folders,
            "The zero-rule receipt omitted a remeasurement directory")
    require(len(traces) == len(set(traces)), "Zero-rule comparison reused an original ingress trace")
    return scales


def check_profiles(baseline, candidate, policy, *, ordinary_release):
    legacy_features = [FROZEN_OBSERVATION_FEATURE.split("/", 1)[1]]
    require(baseline.keys() == candidate.keys() == {"host", "image"}
            and baseline["host"]["features"] == legacy_features
            and candidate["host"]["features"] == ([] if ordinary_release else legacy_features)
            and not baseline["image"]["features"] and not candidate["image"]["features"]
            and all(baseline[name]["profile"] == unit["profile"]
                    and unit["profile"]["opt_level"] == policy["host_profile"]["opt_level"]
                    for name, unit in candidate.items()),
            "Zero-rule roles used a different Release profile or unexpected Cargo feature selection")


def read_zero_index(receipt, policy, points, *, archived=False, suite="foundation"):
    """Read the exact requested observation roster and its original environment."""
    work = inside(receipt.parent / DIRECTORY)
    index = read_receipt(receipt)
    expected = list(selected_scales(policy, points))
    check_zero_method(index, policy, suite, archived=archived)
    require(index["scales"] == expected
            and type(index["pairs"]) is int and index["pairs"] >= policy["comparison"]["minimum_pairs"]
            and index["machine"] == platform.machine() and index["compiler"] == toolchain(),
            "Zero-rule comparison lacks all registered scales, pairs, machine or toolchain")
    return work, index


def replay_zero_index(work, index, policy, *, benchmark=BENCHMARK, suite="foundation"):
    """Replay the actual builds and physical observations in the original roster."""
    local = index["inputs_sha256"]
    ordinary_release = index["schema_version"] >= 3
    check_zero_method(index, policy, suite, archived=not ordinary_release)
    require(source_identity(local) == index["source_sha256"]["candidate"], "The recorded zero-rule source changed")
    baselines = {baseline_role(policy, points, suite=suite) for points in index["scales"]}
    roles = baselines | {"candidate"}
    require(index["products"].keys() == index["source_sha256"].keys() == roles,
            "The zero-rule comparison omitted a registered Release role")
    observer = policy["baseline_reference"]["observer_sources"][SCOPE]
    for name in ("peer", "validator"):
        verified_executable(index[name])
    configs = {}
    for role, products in index["products"].items():
        if role in baselines:
            source, target = work / role, work / "baseline-target"
            commit, frozen, _, overlay = baseline_sources(policy, SCOPE, cancellation_repair=role == "baseline-repaired")
            staged = {**frozen, **overlay}
            require(commit == index["baseline_commit"]
                    and source_identity(frozen) == index["baseline_git_source_sha256"]
                    and source_identity(staged) == index["source_sha256"][role]
                    and (ordinary_release or staged[observer] == local[observer])
                    and all(digest(source / path) == value for path, value in staged.items()),
                    "The approved zero-rule Git baseline or its registered overlay differs")
        else:
            source, target = ROOT, ROOT / "target"
        features = () if role == "candidate" and ordinary_release else (FROZEN_OBSERVATION_FEATURE,)
        configs[role] = verify_build(work / f"{role}-build", source, target, features,
                                     {"image": MODBUS_IMAGE}, products)
    for role in baselines:
        check_profiles(configs[role], configs["candidate"], policy, ordinary_release=ordinary_release)
    require(index["cargo_events_sha256"] == {
        role: digest(work / f"{role}-build" / "cargo.jsonl") for role in configs
    }, "The actual zero-rule Cargo events changed")
    return summary(index, policy, compare_scales(work, policy, index, replay=True, benchmark=benchmark, suite=suite))


def verify_zero_rules(receipt, policy, sources, *, points=None, suite="foundation"):
    """Independently replay current scales and an eligible retained 100,000-point scope."""
    retained = read_receipt(receipt).get("retained_100000")
    require(not retained or (points is None and suite == "foundation"),
            "A retained zero-rule scope can only supplement the complete historical foundation roster")
    if retained:
        verify_frozen_product(policy["fixed_dirty_baseline_limits"]["frozen_candidate_commit"])
    work, index = read_zero_index(receipt, policy, (1000, 10_000) if retained else points, suite=suite)
    local = index["inputs_sha256"]
    require({path.relative_to(ROOT).as_posix() for path in observer_inputs(policy, suite=suite)} <= local.keys()
            and set(local) <= sources.keys() and all(sources[path] == value for path, value in local.items()),
            "The measured source differs from the current zero-rule workload")
    result = replay_zero_index(work, index, policy, suite=suite)
    if not retained:
        return result
    from performance.frozen_observations import replay_large_zero_scale

    prior = replay_large_zero_scale(retained, policy)
    result["scales"].extend(prior["measurement"]["scales"])
    result["retained_100000"] = {
        **prior["sampling"], "roles": prior["measurement"]["roles"],
        "cargo_events_sha256": prior["measurement"]["cargo_events_sha256"],
    }
    limits = policy["comparison"]
    result["complete"] = (
        tuple(scale["points"] for scale in result["scales"]) == registered_scales(policy)
        and all(scale["thermally_matched_pairs"] >= limits["minimum_pairs"]
                and scale["comparison"]["meets_minimum_throughput"] is True for scale in result["scales"])
    )
    result["formal_pairs"] += prior["measurement"]["formal_pairs"]
    return result


def paired_observations(work, policy, modbus_peer, validator, points, pair_count, *, suite="foundation"):
    """Build and measure using the current workspace and the approved Git baseline."""
    selected = selected_scales(policy, points)
    method = lifecycle_cancellation_policy(policy, suite)
    require(pair_count > 0, "Invalid zero-rule comparison selection")
    require(all(path.is_file() and os.access(path, os.X_OK) for path in (modbus_peer, validator)),
            "Zero-rule comparison needs the independent Modbus peer and XML validator")
    work.mkdir(exist_ok=True)
    required = observer_inputs(policy, suite=suite)
    sources = workspace_inputs(work / "source-before", required)
    profile = release_profile(ROOT)
    require(policy["host_profile"]["cargo_profile"] == "release"
            and all(profile.get(key.replace("_", "-")) == value for key, value in policy["host_profile"].items()
                    if key != "cargo_profile"), "The current build differs from the registered Release profile")
    compiler = subprocess.check_output(
        ["rustup", "show", "active-toolchain"], cwd=ROOT, text=True, timeout=15
    ).split()[0]
    environment = dict(os.environ, RUSTUP_TOOLCHAIN=compiler, CARGO_TARGET_DIR=str(ROOT / "target"))
    environment.pop("CARGO_BUILD_BUILD_DIR", None)
    environment.setdefault("CARGO_BUILD_JOBS", "2")
    products, source_digests, baseline_configs = {}, {}, {}
    baseline_environment = baseline_build_environment(work, environment)
    for role in sorted({baseline_role(policy, count, suite=suite) for count in selected}):
        checkout = work / role
        reference, frozen, staged, _, _ = stage_baseline(
            checkout, policy, SCOPE, cancellation_repair=role == "baseline-repaired",
        )
        require(release_profile(checkout) == profile and frozen["rust-toolchain.toml"] == sources["rust-toolchain.toml"],
                "The baseline and current builds must share the registered Release profile and compiler")
        products[role], baseline_configs[role] = build(
            work / f"{role}-build", checkout, baseline_environment, features=(FROZEN_OBSERVATION_FEATURE,),
        )
        source_digests[role] = source_identity(staged)
    candidate, current = build(work / "candidate-build", ROOT, environment, features=())
    for config in baseline_configs.values():
        check_profiles(config, current, policy, ordinary_release=True)
    products["candidate"] = candidate
    source_digests["candidate"] = source_identity(sources)
    index = {
        "schema_version": 5 if method else 3, **reference, "scales": list(selected), "pairs": pair_count,
        **({"baseline_method": method} if method else {}),
        "baseline_git_source_sha256": source_identity(frozen), "inputs_sha256": sources, "source_sha256": source_digests,
        "compiler": toolchain(), "machine": platform.machine(),
        "peer": artifact(modbus_peer), "validator": artifact(validator),
        "products": products,
        "cargo_events_sha256": {role: digest(work / f"{role}-build" / "cargo.jsonl") for role in products},
    }
    scales = compare_scales(work, policy, index, replay=False, suite=suite)
    require(sources == workspace_inputs(work / "source-after", required),
            "The main source or registered zero-rule fixture changed during measurement")
    save(work / RECEIPT, index)
    return summary(index, policy, scales)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--modbus-peer", type=Path, required=True)
    parser.add_argument("--validator", type=Path, required=True)
    parser.add_argument("--points", choices=("all", *(str(points) for points in SCALES)), default="1000")
    parser.add_argument("--pairs", type=int, default=1)
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("The number of alternating pairs must be positive")
    try:
        policy = json.loads(REGISTRY.read_bytes())
        points = None if args.points == "all" else int(args.points)
        with TemporaryDirectory(prefix="foundation-zero-rules-", dir=ROOT / "target") as directory:
            result = paired_observations(Path(directory), policy, args.modbus_peer, args.validator, points, args.pairs)
        scales = result["scales"]
        if points is not None:
            result.update(result.pop("scales")[0])
        print(json.dumps(result))
        if any(run["state"] != "OBSERVED" for scope in scales for pair in scope["pairs"]
               for run in pair["measured"].values()):
            parser.exit(1, "At least one zero-rule comparison did not reach its observed terminal state.\n")
        if any(scope["comparison"].get("meets_minimum_throughput") is False for scope in scales):
            parser.exit(1, "At least one zero-rule input size is below the minimum throughput retention.\n")
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Zero-rule comparison failed: {error}\n")


if __name__ == "__main__":
    main()
