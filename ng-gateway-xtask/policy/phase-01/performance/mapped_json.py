"""Reconcile mapped-JSON bytes and encoder scopes from one real Kafka run."""

from calendar import timegm
from collections import deque
from datetime import datetime
from hashlib import sha256
import json

from check import require, unique_object
from execution import MAXIMUM_LOG_BYTES
from performance.ingress import distribution

MAXIMUM_PAYLOAD_BYTES = 1024 * 1024
MAXIMUM_TOPIC_BYTES = 512 * 1024 * 1024

WINDOW_NS = 20_000_000_000
WARMUP_NS = 5_000_000_000
ROUTES = ("a", "b")


def exact_tsv(path, width):
    """Reject malformed observer files before using any measurements."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, f"Oversized mapping trace: {path.name}")
    with path.open("rb") as stream:
        for line in stream:
            require(line.endswith(b"\n") and len(line) <= 512, f"Incomplete mapping record: {path.name}")
            fields = line[:-1].decode("ascii").split("\t")
            require(len(fields) == width, f"Unexpected mapping record fields: {path.name}")
            yield fields


def encoder_rows(path, points, pid, app):
    records = {}
    for fields in exact_tsv(path, 8):
        process, sequence, owner, observed, compilations, compile_ns, elapsed_ns, written = map(int, fields)
        require(process == pid and owner == app and sequence == len(records) and observed == points
                and compilations in (0, 1) and (compile_ns > 0) == (compilations == 1)
                and 0 <= compile_ns <= elapsed_ns and 0 < written <= MAXIMUM_PAYLOAD_BYTES,
                "Invalid or unsuccessful mapped encoder observation")
        key = sequence
        require(key not in records, "Repeated mapped encoder sequence")
        records[key] = {"points": observed, "compilations": compilations, "compile_ns": compile_ns,
                        "elapsed_ns": elapsed_ns, "written": written}
    require(records, "No actual mapped JSON encoder outcomes")
    return records


def broker_rows(path, route, points):
    """Keep the broker's partition order even when two records share a wall timestamp."""
    require(path.stat().st_size <= MAXIMUM_TOPIC_BYTES, "Oversized independent Kafka payload trace")
    observed = deque()
    latest = None
    retired = False
    newer_retained = 0
    with path.open("rb") as stream:
        for line in stream:
            require(line.endswith(b"\n") and len(line) <= MAXIMUM_PAYLOAD_BYTES + 1, "Incomplete or oversized broker record")
            payload = line[:-1]
            body = json.loads(payload, object_pairs_hook=unique_object)
            mapped, canonical = body["mapped"], body["samples"]
            timestamp, values = mapped["batchTime"], canonical["values"]
            require(type(timestamp) is int and timestamp > 0
                    and type(mapped["points"]) is int and mapped["points"] == len(values) == points
                    and mapped["revision"] == route and canonical["kind"] == "telemetry"
                    and body.get("sampleContract") == "boot",
                    "Actual broker bytes lack the expected mapping revision and observation identity")
            registers = [sample["value"] for sample in values]
            require(mapped["registers"] == registers and all(type(value) is int for value in registers)
                    and sorted(registers) == list(range(points)),
                    "Mapped JSON did not preserve the original Modbus register values")
            originals = {sample["pointId"]: (sample["pointKey"], sample["value"], sample["receivedTime"],
                                            sample["origin"]) for sample in values}
            require(len(originals) == points, "A mapped payload repeated an original point identity")
            state = {(sample["updateKind"], sample["freshness"]) for sample in values}
            require(not retired, f"Mapped route {route} delivered after its input retired")
            if state == {("observation", "current")}:
                latest = originals
            else:
                require(state == {("freshness", "recovering")} and latest is not None
                        and originals.keys() == latest.keys()
                        and all(originals[point][:2] == prior[:2] and originals[point][3] == prior[3]
                                for point, prior in latest.items())
                        and all(sample["dataTime"]["origin"] == "gatewayStateChanged" for sample in values),
                        "A mapped lifecycle notification does not preserve its latest physical observation")
                if originals != latest:
                    for sample in values:
                        require(isinstance(sample["dataTime"].get("time"), str),
                                "A mapped lifecycle notification does not preserve its latest physical observation")
                        previous = datetime.fromisoformat(latest[sample["pointId"]][2])
                        received = datetime.fromisoformat(sample["receivedTime"])
                        changed = datetime.fromisoformat(sample["dataTime"]["time"])
                        require(previous.tzinfo is not None and received.tzinfo is not None and changed.tzinfo is not None
                                and previous <= received <= changed
                                and timegm(changed.utctimetuple()) * 1000 + changed.microsecond // 1000 == timestamp,
                                "A mapped lifecycle notification does not preserve its latest physical observation")
                    newer_retained += 1
                retired = True
            observed.append((timestamp, len(payload), sha256(payload).hexdigest(), not retired))
    require(observed, f"The broker observed no original mapping payload for route {route}")
    return observed, newer_retained


def mapped_round(timing, allocations, broker, points, pid, app, *, complete_peer_scans=None):
    """Bind successful compilation, encoding, allocation and broker bytes by original identity."""
    records = encoder_rows(timing, points, pid, app)
    source = {route: broker_rows(broker[route], route, points) for route in ROUTES}
    deliveries = {route: result[0] for route, result in source.items()}
    retained = sum(result[1] for result in source.values())
    observed = {route: [] for route in ROUTES}
    for fields in exact_tsv(allocations, 10):
        process, sequence, owner, start_ns, duration_ns, count, used, state = map(int, fields[:8])
        route, timestamp = fields[8], int(fields[9])
        require(process == pid and owner == app and sequence in records
                and route in ROUTES and deliveries[route]
                and state == 1 and start_ns >= 0 and duration_ns > 0 and 0 < count <= used,
                "A mapped encoder result lacks its actual allocation and broker observation")
        actual_timestamp, actual_bytes, digest, physical = deliveries[route].popleft()
        require(actual_timestamp == timestamp,
                "A mapped encoder result lacks its actual allocation and broker observation in partition order")
        encoded = records.pop(sequence)
        require(encoded["written"] == actual_bytes and encoded["elapsed_ns"] <= duration_ns,
                "Committed broker bytes differ from the original bounded encoding")
        observed[route].append({**encoded, "timestamp_ms": timestamp, "started_ns": start_ns,
                                "end_ns": start_ns + duration_ns, "allocations": count, "allocated_bytes": used,
                                "payload_sha256": digest, "physical_observation": physical})
    require(not records and not any(deliveries.values()) and all(observed.values()),
            "A mapped revision omitted a real encoder or broker result")
    transitions = {route: sorted(records, key=lambda record: record["started_ns"])
                   for route, records in observed.items()}
    require(transitions["a"][-1]["end_ns"] <= transitions["b"][0]["started_ns"],
            "A prior route was still encoding after the actual route change")
    # The first complete encoding is used only after its broker delivery is verified.
    initial = transitions["a"][0]["end_ns"]
    start, end = initial + WARMUP_NS, initial + WARMUP_NS + WINDOW_NS
    steady = [record for record in transitions["a"] if start <= record["end_ns"] < end]
    require(steady and transitions["a"][-1]["end_ns"] >= end
            and all(transitions[route][0]["compilations"] == 1
                    and transitions[route][0]["physical_observation"] for route in ROUTES),
            "The observed route lacks the full steady window or an actual cold revision compilation")
    require(all(record["physical_observation"] for record in steady),
            "The steady mapping window includes a lifecycle-only notification")
    require(len({record["timestamp_ms"] for record in steady}) == len(steady),
            "The measured mapping window did not preserve distinct physical batch identities")
    physical = {route: sum(row["physical_observation"] for row in rows) for route, rows in transitions.items()}
    require(retained == 0 or complete_peer_scans is not None and complete_peer_scans >= sum(physical.values()) + retained,
            "A mapped lifecycle notification does not preserve its latest physical observation without an independent read")
    return {"accepted_points": sum(record["points"] for record in steady), "window_ns": WINDOW_NS,
            "compile_latency_ns": distribution([record["compile_ns"] for record in steady]),
            "encode_latency_ns": distribution([record["elapsed_ns"] for record in steady]),
            "allocation_count": sum(record["allocations"] for record in steady),
            "allocated_bytes": sum(record["allocated_bytes"] for record in steady),
            "copied_payload_bytes": sum(record["written"] for record in steady),
            "observed_revisions": transitions,
            "physical_records": physical, "newer_retained_observations": retained}
