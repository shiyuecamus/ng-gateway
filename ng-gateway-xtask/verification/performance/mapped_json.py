"""Reconcile mapped-JSON bytes and encoder scopes from one real Kafka run."""

from calendar import timegm
from collections import deque
from datetime import datetime
from hashlib import sha256
import json

from check import require, unique_object
from execution import MAXIMUM_LOG_BYTES
from performance.ingress import distribution
from performance.mapped_delivery import nanoseconds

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


def activation_rows(path, points, pid, app):
    """Reconcile encodings against the actual compiler call that produced their retained plan."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized compiled mapping trace")
    plans, records = {}, {}
    with path.open("rb") as stream:
        for raw in stream:
            require(raw.endswith(b"\n") and len(raw) <= 512, "Incomplete mapping activation or use")
            event, *fields = raw[:-1].decode("ascii").split("\t")
            if event == "compile":
                require(len(fields) == 7, "Missing mapping compiler observation fields")
                process, plan, start, elapsed, succeeded, allocations, allocated = map(int, fields)
                require(process == pid and plan > 0 and plan not in plans and start >= 0 and elapsed > 0
                        and succeeded == 1 and 0 < allocations <= allocated, "Invalid measured mapping compilation")
                plans[plan] = {"started_ns": start, "compile_ns": elapsed, "allocations": allocations,
                               "allocated_bytes": allocated}
            else:
                require(event == "encode" and len(fields) == 10, "Invalid mapped encoder observation")
                process, sequence, owner, observed, plan, start, elapsed, written, timestamp, first_point = map(int, fields)
                require(process == pid and owner == app and sequence not in records and sequence >= 0
                        and 0 < observed <= points and elapsed > 0 and 0 < written <= MAXIMUM_PAYLOAD_BYTES
                        and timestamp > 0 and first_point > 0
                        and plan in plans and start >= plans[plan]["started_ns"] + plans[plan]["compile_ns"],
                        "Mapped delivery did not use a previously compiled activation")
                records[sequence] = {"points": observed, "plan": plan, "codec_started_ns": start,
                                     "elapsed_ns": elapsed, "written": written, "codec_timestamp_ms": timestamp, "first_point": first_point}
    require(plans and records and set(records) == set(range(len(records))),
            "Missing or discontinuous actual mapped encoder observations")
    return records, plans


def broker_rows(path, route, points, *, fragmented, lineage=None):
    """Reconstruct complete physical batches from independent partition records and their registered point keys."""
    require(path.stat().st_size <= MAXIMUM_TOPIC_BYTES, "Oversized independent Kafka payload trace")
    observed, identities, latest = deque(), {}, {}
    physical_groups, retired_points, newer_retained = {}, {}, set()
    full_records = 0
    expected = set(range(points))
    retired = False
    with path.open("rb") as stream:
        for line in stream:
            require(line.endswith(b"\n") and len(line) <= MAXIMUM_PAYLOAD_BYTES + 1, "Incomplete or oversized broker record")
            payload = line[:-1]
            body = json.loads(payload, object_pairs_hook=unique_object)
            mapped, canonical = body["mapped"], body["samples"]
            timestamp, values = mapped["batchTime"], canonical["values"]
            require(type(timestamp) is int and timestamp > 0 and type(mapped["points"]) is int
                    and mapped["points"] == len(values) and 0 < len(values) <= points
                    and (fragmented or len(values) == points) and mapped["revision"] == route
                    and canonical["kind"] == "telemetry" and body.get("sampleContract") == "boot",
                    "Actual broker bytes lack the mapping revision, fragment size or observation identity")
            registers = [sample["value"] for sample in values]
            require(mapped["registers"] == registers and all(type(value) is int for value in registers)
                    and set(registers) <= expected and len(set(registers)) == len(values),
                    "Mapped JSON did not preserve the original Modbus register values")
            originals = {}
            for sample in values:
                point, key, value = sample["pointId"], sample["pointKey"], sample["value"]
                require(type(point) is int and point > 0 and key == f"p1-0-{value}" and point not in originals
                        and identities.setdefault(point, key) == key, "Mapped point identity differs from the registered input")
                originals[point] = (key, value, sample["receivedTime"], sample["origin"])
            if lineage is not None:
                lineage.broker(route, timestamp, values)
            states = {(sample["updateKind"], sample["freshness"]) for sample in values}
            physical = states == {("observation", "current")}
            if physical:
                require(not retired, f"Mapped route {route} delivered a new observation after retirement")
                if fragmented:
                    if lineage is None:
                        seen = physical_groups.setdefault(timestamp, set())
                        require(seen.isdisjoint(registers), "Mapped physical revision repeated a point across fragments")
                        seen.update(registers)
                    else:
                        physical_groups[timestamp] = None
                else:
                    # Each historical broker record contains one whole physical read. Its millisecond timestamp can repeat.
                    full_records += 1
                latest.update(originals)
            else:
                require(latest and states in ({("freshness", "stale")}, {("freshness", "recovering")})
                        and all(sample["dataTime"]["origin"] == "gatewayStateChanged" for sample in values)
                        and (lineage is not None or not retired_points.keys() & originals.keys()),
                        "Invalid or duplicated mapped retirement evidence")
                for sample in values:
                    point = sample["pointId"]
                    require(point in latest, "A retired mapped point has no physical predecessor")
                    transition = (sample["freshness"], sample["dataTime"].get("time"), originals[point])
                    if point in retired_points:
                        previous_state, previous_time, previous_original = retired_points[point]
                        require(lineage is not None and transition[0] != previous_state
                                and nanoseconds(transition[1]) > nanoseconds(previous_time)
                                and previous_original == originals[point],
                                "Duplicated or regressing mapped freshness transition")
                    retired_points[point] = transition
                    if originals[point] == latest[point]:
                        continue
                    require(isinstance(sample["dataTime"].get("time"), str),
                            "A mapped lifecycle notification has no state-change time")
                    previous = datetime.fromisoformat(latest[point][2])
                    received = datetime.fromisoformat(sample["receivedTime"])
                    changed = datetime.fromisoformat(sample["dataTime"]["time"])
                    require(previous.tzinfo and received.tzinfo and changed.tzinfo and previous <= received <= changed
                            and timegm(changed.utctimetuple()) * 1000 + changed.microsecond // 1000 == timestamp,
                            "A mapped lifecycle notification does not preserve its latest physical observation")
                    newer_retained.add(timestamp)
                retired = True
            observed.append((timestamp, len(payload), sha256(payload).hexdigest(), physical, len(values), values[0]["pointId"]))
    physical_records = len(physical_groups) if fragmented else full_records
    require(observed and physical_records and len(identities) == points,
            f"Kafka route {route} did not deliver its entire registered point roster")
    if lineage is None:
        require(all(group == expected for group in physical_groups.values()),
                f"Missing points in a physical mapped revision on route {route}")
    return observed, len(newer_retained), physical_records


def mapped_round(timing, allocations, broker, points, pid, app, *, complete_peer_scans=None, lineage=None):
    """Bind successful compilation, encoding, allocation and broker bytes by original identity."""
    activation_compiled = lineage is not None
    records, plans = (activation_rows(timing, points, pid, app) if activation_compiled
                      else (encoder_rows(timing, points, pid, app), {}))
    source = {route: broker_rows(broker[route], route, points, fragmented=activation_compiled, lineage=lineage) for route in ROUTES}
    deliveries = {route: outcome[0] for route, outcome in source.items()}
    plan_for, encodings = {}, {}
    if activation_compiled:
        require(len(plans) == len(ROUTES), "Missing or repeated mapping activation")
        plan_for = dict(zip(ROUTES, sorted(plans, key=lambda p: plans[p]["started_ns"]), strict=True))
        encodings = {(row["plan"], row["codec_timestamp_ms"], row["first_point"]): sequence
                     for sequence, row in records.items()}
        require(len(encodings) == len(records), "Ambiguous compiled mapping fragment identity")
        for route, rows in list(deliveries.items()):
            indexed = {(r[0], r[5]): r for r in rows}
            require(len(indexed) == len(rows), "Repeated broker fragment identity")
            deliveries[route] = indexed
    retained = sum(result[1] for result in source.values())
    observed = {route: [] for route in ROUTES}
    allocated_sequences = set()
    for fields in exact_tsv(allocations, 11 if activation_compiled else 10):
        process, sequence, owner, start_ns, duration_ns, count, used, state = map(int, fields[:8])
        route, timestamp = fields[8], int(fields[9])
        require(process == pid and owner == app and sequence >= 0 and sequence not in allocated_sequences
                and route in ROUTES and deliveries[route] and state == 1 and start_ns >= 0
                and duration_ns > 0 and 0 < count <= used, "Missing actual mapped allocation or broker observation")
        allocated_sequences.add(sequence)
        if activation_compiled:
            first = int(fields[10])
            require((timestamp, first) in deliveries[route] and (plan_for[route], timestamp, first) in encodings,
                    "A measured mapping allocation has no matching codec and independent broker fragment")
            broker_result = deliveries[route].pop((timestamp, first))
            codec_sequence = encodings.pop((plan_for[route], timestamp, first))
        else:
            broker_result = deliveries[route].popleft()
            codec_sequence = sequence
        actual_timestamp, actual_bytes, digest, physical, length, _ = broker_result
        require(actual_timestamp == timestamp and codec_sequence in records, "A mapped delivery lost its encoder identity")
        encoded = records.pop(codec_sequence)
        require(encoded["points"] == length and encoded["written"] == actual_bytes and encoded["elapsed_ns"] <= duration_ns,
                "Committed broker bytes differ from the original bounded encoding")
        observed[route].append({**encoded, "timestamp_ms": timestamp, "started_ns": start_ns,
                                "end_ns": start_ns + duration_ns, "allocations": count, "allocated_bytes": used,
                                "payload_sha256": digest, "physical_observation": physical})
    require(not records and not encodings and allocated_sequences == set(range(len(allocated_sequences)))
            and not any(deliveries.values()) and all(observed.values()),
            "A mapped revision omitted a real encoder or broker result")
    transitions = {route: sorted(records, key=lambda record: record["started_ns"])
                   for route, records in observed.items()}
    require(transitions["a"][-1]["end_ns"] <= transitions["b"][0]["started_ns"],
            "A prior route was still encoding after the actual route change")
    # The first complete encoding is used only after its broker delivery is verified.
    initial = transitions["a"][0]["end_ns"]
    start, end = initial + WARMUP_NS, initial + WARMUP_NS + WINDOW_NS
    physical_batches = {}
    for record in transitions["a"]:
        if record["physical_observation"]:
            physical_batches.setdefault(record["timestamp_ms"], []).append(record)
    steady = [record for group in physical_batches.values() if start <= max(r["end_ns"] for r in group) < end
              for record in group]
    require(steady and transitions["a"][-1]["end_ns"] >= end
            and all(transitions[route][0]["physical_observation"] for route in ROUTES),
            "The observed route lacks the full steady window or its first physical record")
    if activation_compiled:
        by_route = {route: {record["plan"] for record in rows} for route, rows in transitions.items()}
        require(all(len(ids) == 1 for ids in by_route.values()) and by_route["a"].isdisjoint(by_route["b"])
                and by_route["a"] | by_route["b"] == set(plans), "Each applied route must use its one measured activation")
        compile_times = [plan["compile_ns"] for plan in plans.values()]
    else:
        require(all(transitions[route][0]["compilations"] == 1 for route in ROUTES),
                "Missing the frozen encoder's actual cold revision compilation")
        compile_times = [record["compile_ns"] for record in steady]
    require(all(record["physical_observation"] for record in steady),
            "The steady mapping window includes a lifecycle-only notification")
    physical = {route: observation[2] for route, observation in source.items()}
    coverage = lineage.finish() if lineage is not None else None
    if coverage is None:
        require(retained == 0 or complete_peer_scans is not None and complete_peer_scans >= sum(physical.values()) + retained,
                "A mapped lifecycle notification does not preserve its latest physical observation without an independent read")
    return {"accepted_points": sum(record["points"] for record in steady), "window_ns": WINDOW_NS,
            "compile_latency_ns": distribution(compile_times),
            "compilation_source": "activation" if activation_compiled else "encoder",
            **({"activations": plans, "delivery_coverage": coverage} if activation_compiled else {}),
            "encode_latency_ns": distribution([record["elapsed_ns"] for record in steady]),
            "allocation_count": sum(record["allocations"] for record in steady),
            "allocated_bytes": sum(record["allocated_bytes"] for record in steady),
            "copied_payload_bytes": sum(record["written"] for record in steady),
            "observed_revisions": transitions,
            "physical_records": physical, "newer_retained_observations": retained}
