"""Exercise per-point latest delivery across a real transient Kafka acknowledgement stall."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Event
from time import monotonic, monotonic_ns
import json
import os
import subprocess

from build_receipt import source_identity, workspace_inputs
from evidence import ROOT, require
from performance.kafka_peer import kafka_command, kafka_peer
from performance.observe_mapped_json import IMAGE_SPEC, SCOPE, observer_inputs, recipe_for, run_round
from performance.observe_zero_rules import MODBUS_IMAGE, REGISTRY, artifact, build, installed_role, verify_build, workbook


POINTS = 1000
SCAN_BOUNDARIES = 12


def confirmed_offset(container, topic):
    output = kafka_command(container, "get-offsets", "--topic", topic, "--time", "-1", timeout=10)
    prefix = topic + ":0:"
    line = output.stdout.decode("ascii").strip()
    require(line.startswith(prefix) and line[len(prefix):].isdigit(), "Missing independent Kafka partition offset")
    return int(line[len(prefix):])


def pause_during_acquisition(container, run, cancelled):
    """Pause only our isolated broker, after its first readback and until physical scans advance."""
    output = run / "output"
    allocations = output / "mapping-allocations.tsv"
    deadline = monotonic() + 60
    while not (allocations.is_file() and allocations.stat().st_size > 0):
        require(not cancelled.wait(.05) and monotonic() < deadline, "No live mapped encoder before the broker stall")
    topic = json.loads((run / "schedule.json").read_bytes())["mapping"]["topic"] + "-a"
    offset = confirmed_offset(container, topic)
    while not offset:
        require(not cancelled.wait(.05) and monotonic() < deadline, "Kafka never confirmed the initial physical batch")
        offset = confirmed_offset(container, topic)
    with (output / "channel-1-peer.jsonl").open("rb") as peer:
        subprocess.run(["docker", "pause", container], check=True, capture_output=True, timeout=10)
        started = monotonic_ns()
        try:
            status = subprocess.check_output(["docker", "inspect", "--format", "{{.State.Paused}}", container], timeout=5)
            require(status.strip() == b"true", "The registered Kafka broker did not enter the pause")
            end = peer.seek(0, 2)
            if end:
                peer.seek(end - 1)
                partial = peer.read(1) != b"\n"
            else:
                partial = False
            deadline = monotonic() + 10
            boundaries = []
            while len(boundaries) < SCAN_BOUNDARIES:
                require(not cancelled.is_set() and monotonic() < deadline, "The source stalled with the isolated broker")
                position = peer.tell()
                line = peer.readline(512)
                if not line.endswith(b"\n"):
                    require(len(line) < 512, "Oversized independent Modbus reply")
                    peer.seek(position)
                    cancelled.wait(.02)
                    continue
                if partial:
                    partial = False
                    continue
                reply = json.loads(line)
                if reply.get("function") == 3 and reply["address"] + reply["quantityOrValue"] == POINTS:
                    boundaries.append((reply["reads"], reply["atNs"]))
        finally:
            subprocess.run(["docker", "unpause", container], check=True, capture_output=True, timeout=10)
    require(all(a[0] < b[0] and a[1] < b[1] for a, b in zip(boundaries, boundaries[1:])),
            "Physical Modbus replies did not advance during the pause")
    return {"initial_broker_offset": offset, "physical_scan_boundaries": len(boundaries),
            "first_read": boundaries[0][0], "last_read": boundaries[-1][0], "pause_ns": monotonic_ns() - started}


def qualify(work, cohort, peer, validator):
    """Bind original source, destination selection and recovered final values to the same Release cohort."""
    work.mkdir()
    registry = json.loads(REGISTRY.read_bytes())
    require(POINTS in registry["workloads"][SCOPE]["points"], "Unregistered mapped convergence scale")
    source = source_identity(workspace_inputs(work / "source", observer_inputs(registry)))
    table = work / "channel-1000.xlsx"
    workbook(table, 1, POINTS)
    inputs = {"source_sha256": source, **installed_role("candidate"), "peer": artifact(Path(peer)),
              "validator": artifact(Path(validator)), "channel": {"channel": 1, "point_rows": POINTS, **artifact(table)}}
    native = {path.stem: path for path in cohort.iterdir() if path.suffix in (".so", ".dylib")}
    require({"libng_driver_modbus", "libng_plugin_kafka"} <= native.keys(), "The mapped convergence cohort is incomplete")
    env = {**os.environ, "CARGO_TARGET_DIR": str(ROOT / "target")}
    products, profile = build(work / "instrumented", ROOT, env, features=(), additional_images={"kafka": IMAGE_SPEC})
    run = work / "mapped"
    with kafka_peer() as broker, ThreadPoolExecutor(max_workers=1) as workers:
        cancelled = Event()
        pause = workers.submit(pause_during_acquisition, broker[0], run, cancelled)
        try:
            outcome = run_round(run, "candidate", products, inputs, {**recipe_for(registry), "points": POINTS}, broker)
        finally:
            cancelled.set()
        witness = pause.result()
    require(outcome["state"] == "PASSED", "Real mapped convergence failed: " + outcome.get("detail", ""))
    require(verify_build(work / "instrumented", ROOT, ROOT / "target", (), {"image": MODBUS_IMAGE, "kafka": IMAGE_SPEC},
                         products) == profile, "Mapped observation artifacts changed during the run")
    coverage = outcome["delivery_coverage"]
    observed = coverage["routes"]["a"]
    require(observed["superseded_at_source"] + observed["superseded_in_ledger"] > 0
            and all(row["final_points"] == POINTS and row["complete_publications"] > 0
                    for row in coverage["routes"].values()), "The actual broker stall did not exercise latest convergence")
    return {"source_sha256": source, "products": {k: v["sha256"] for k, v in products.items()},
            "independent_broker_image": outcome["broker_image"], "pause": witness, "delivery_coverage": coverage,
            "physical_coverage": outcome["physical_coverage"], "input_fences": outcome["input_fences"],
            "observations_sha256": outcome["observations_sha256"]}
