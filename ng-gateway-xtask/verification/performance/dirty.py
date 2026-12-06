"""Reconcile change-only ready work with original Modbus replies and broker acknowledgements."""

from collections import defaultdict, deque
import json
from uuid import UUID

from check import require, unique_object
from execution import MAXIMUM_LOG_BYTES
from performance.ingress import NANOSECONDS_PER_SECOND
from performance.paired_receipt import read_receipt

MAX_ROWS = 200_000
UPDATE_KINDS = {"observation", "freshness"}
FRESHNESS_STATES = {"unknown", "current", "recovering", "stale"}


def lines(path):
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, f"Oversized actual dirty observation: {path.name}")
    with path.open() as stream:
        for index, line in enumerate(stream, 1):
            require(index <= MAX_ROWS and line.endswith("\n"), f"Unusable actual dirty observation: {path.name}")
            yield line.rstrip("\n")


def nonnegative(fields):
    require(all(field.isascii() and field.isdecimal() and len(field) <= 20 for field in fields),
            "Invalid original dirty work counter")
    return tuple(map(int, fields))


def values(fields):
    observed = {}
    for field in fields:
        identity, value = field.split("=")
        identity, = nonnegative((identity,))
        require(identity > 0 and identity not in observed, "Repeated or invalid dirty point identity")
        observed[identity] = None if value == "-" else nonnegative((value,))[0]
    return observed


def submitted_points(fields, typed_submissions):
    """Read the original sample kind, or the registered legacy scalar format."""
    if not typed_submissions:
        return values(fields)
    scalars, classes = [], []
    for field in fields:
        tokens = field.split(":")
        require(len(tokens) == 3 and tokens[1] in UPDATE_KINDS and tokens[2] in FRESHNESS_STATES,
                "The candidate submission omitted its original sample classification")
        scalar, kind, freshness = tokens
        scalars.append(scalar)
        classes.append((kind, freshness))
    return {point: (value, kind, freshness) for (point, value), (kind, freshness)
            in zip(values(scalars).items(), classes, strict=True)}


def current_observations(points):
    return {point: value for point, (value, kind, freshness) in points.items()
            if kind == "observation" and freshness == "current"}


def parse_trace(path, *, typed_submissions=False):
    """Read collection and latest-state transitions recorded at original ownership boundaries."""
    offers, commits, attempts, completions = {}, {}, {}, {}
    builds, scans, retries, replacements = [], [], [], defaultdict(list)
    for line in lines(path):
        stage, clock, *fields = line.split("\t")
        at, = nonnegative((clock,))
        if stage in {"offer", "commit"}:
            identity = nonnegative(fields[:4])
            require(len(identity) == 4 and min(identity) > 0, "Invalid original dirty collection identity")
            if stage == "offer":
                require(len(fields) == 4 and identity not in offers, "A dirty batch was offered twice")
                offers[identity] = at
            else:
                accepted, unavailable, count = nonnegative(fields[4:7])
                points = values(fields[7:])
                require(identity not in commits and accepted + unavailable > 0 and len(points) == min(100, count)
                        and count <= accepted + unavailable and identity in offers and offers[identity] <= at,
                        "The dirty batch was not committed by its original offered attempt")
                commits[identity] = at, accepted, unavailable, count, points
        elif stage == "build":
            device, points, envelopes = nonnegative(fields)
            require(device > 0 and (points == 0) == (envelopes == 0), "Invalid actual snapshot build")
            builds.append((at, device, points, envelopes))
        elif stage == "scan":
            visited, waiting, selected = nonnegative(fields)
            require(visited > 0 and visited >= waiting + selected, "Invalid actual ready queue visits")
            scans.append((at, visited, waiting, selected))
        elif stage == "retry":
            point, = nonnegative(fields)
            require(point > 0, "Actual retry did not name its point")
            retries.append(at)
        elif stage == "submit":
            identity, count, *points = fields
            identifier = UUID(identity)
            count, = nonnegative((count,))
            points = submitted_points(points, typed_submissions)
            require(identifier not in attempts and count > 0 and len(points) == min(100, count),
                    "Actual latest-state work has repeated or incomplete submission identities")
            attempts[identifier] = at, count, points
        elif stage == "complete":
            identity, ack = fields
            identifier = UUID(identity)
            require(identifier in attempts and identifier not in completions and at >= attempts[identifier][0]
                    and ack in {"0", "1"}, "Actual acknowledgement did not name its pending delivery")
            completions[identifier] = at, ack == "1"
        elif stage == "replace":
            identifier, *detail = fields
            point, previous, next_value = nonnegative(detail)
            require(point > 0 and previous <= 65535 and next_value <= 65535 and previous != next_value,
                    "A latest-state replacement did not name two distinct actual values")
            pending = None if identifier == "ready" else UUID(identifier)
            replacements[point, previous].append((at, pending, next_value))
        else:
            raise ValueError(f"Unexpected dirty workload boundary {stage}")
    return offers, commits, builds, scans, retries, attempts, completions, replacements


def physical_generations(path, count, hold, observation):
    """Keep only the independently observed reply where the configured points changed."""
    generations = {}
    reading = iter(lines(path))
    start = json.loads(next(reading), object_pairs_hook=unique_object)
    require(start["mode"] == "tcp" and start["library"] == "3.2.0", "Wrong independent Modbus peer")
    frames, final, first_held = 0, None, None
    for line in reading:
        final = json.loads(line, object_pairs_hook=unique_object)
        if "function" not in final:
            continue
        frames += 1
        require(final["function"] == 3 and final["reads"] == frames and final["writes"] == 0
                and 0 <= final["address"] < final["address"] + final["quantityOrValue"] <= 1000,
                "The physical response left the configured reference holding registers")
        changed = final["unit"] == 1 and final["address"] == 0 and final["quantityOrValue"] >= count
        if changed:
            generation, value, at = final["generation"], final["firstValue"], final["atNs"]
            require(value == 65535 - generation and final["changedRegisters"] == count
                    and type(at) is int and at > max(generations.values(), default=-1),
                    "The independent Modbus bank yielded a different physical generation")
            if final.get("held") is True:
                require(generations and generation == len(generations) and value in generations,
                        "The physical peer changed its value after the measured input ended")
                if first_held is None:
                    first_held = final
            else:
                require(first_held is None and generation == len(generations) + 1 and value not in generations,
                        "The independent Modbus bank resumed changing its original values")
                generations[value] = at
        else:
            require("generation" not in final and "changedRegisters" not in final,
                    "An unrelated physical response changed during the registered workload")
    window = (observation["warmup_seconds"] + observation["measurement_seconds"]) * NANOSECONDS_PER_SECOND
    require(generations and first_held and hold["reply"] == first_held
            and min(generations.values()) + window <= first_held["atNs"]
            and final and final["active"] == 0 and final["reads"] == frames and final["writes"] == 0,
            "The peer did not hold the original value after the complete measured window and retire")
    return generations


def broker_receipts(path, device_name, point_ids, drained_bytes, *, typed_submissions=False):
    """Verify QoS1 frames throughout retirement and select the ACK prefix at queue drain."""
    require(type(drained_bytes) is int and 0 < drained_bytes <= path.stat().st_size,
            "The original queue drain does not name a bounded MQTT acknowledgement prefix")
    acknowledged, receipts = set(), defaultdict(deque)
    byte_count = prefix_packets = 0
    drain_boundary = False
    observation_prefix = False
    for line in lines(path):
        byte_count += len(line.encode()) + 1
        before_drain = byte_count <= drained_bytes
        prefix_packets += before_drain
        drain_boundary |= byte_count == drained_bytes
        raw = json.loads(line, object_pairs_hook=unique_object)
        packet = raw["connection"], raw["packet"], raw["sent_ns"]
        require(packet not in acknowledged and raw["lane"] == 0 and 0 < raw["packet"] <= 65535
                and 0 < raw["sent_ns"] <= raw["broker_ack_ns"] <= raw["ack_ns"],
                "Missing original dirty-work MQTT acknowledgement")
        acknowledged.add(packet)
        payload = json.loads(raw["payload"], object_pairs_hook=unique_object)
        require(set(payload) == {device_name} and payload[device_name],
                "Actual dirty payload names a different registered device")
        samples = {}
        for block in payload[device_name]:
            values_at_timestamp = block["values"]
            require(type(block["ts"]) is int and block["ts"] > 0 and not samples.keys() & values_at_timestamp.keys(),
                    "An original MQTT publish repeated a selected point across timestamps")
            samples.update(values_at_timestamp)
        require(samples and set(samples) <= point_ids.keys(), "Actual broker received an unrelated point")
        if typed_submissions:
            points = {point_ids[key]: (sample["value"], sample["updateKind"], sample["freshness"])
                      for key, sample in samples.items()}
            require(all(kind in UPDATE_KINDS and freshness in FRESHNESS_STATES
                        and (value is None or type(value) is int and 0 <= value <= 65535)
                        for value, kind, freshness in points.values()),
                    "Actual broker payload lost its original sample classification or UInt16 value")
            observation = current_observations(points)
            signature = points
        else:
            observation = {point_ids[key]: sample["value"] for key, sample in samples.items()
                           if sample["updateKind"] == "observation" and sample["freshness"] == "current"}
            signature = observation
        scored = bool(observation) and (typed_submissions or len(observation) == len(samples))
        if scored:
            require(all(type(value) is int and 0 <= value <= 65535 for value in observation.values()),
                    "Actual dirty delivery lost a real UInt16 observation")
        if before_drain and (typed_submissions or scored):
            # A typed lifecycle-only packet may be one fragment of a mixed submission.
            receipts[tuple(sorted(signature.items()))].append(packet)
            observation_prefix |= scored
    require(drain_boundary and observation_prefix, "Queue drain omitted a complete independent MQTT acknowledgement prefix")
    return receipts, prefix_packets, len(acknowledged) - prefix_packets


def consume_acknowledgements(receipts, observed):
    """Match a delivery to its original MQTT packets, including disjoint encoded fragments."""
    key = tuple(sorted(observed.items()))
    if receipts.get(key):
        return [receipts[key].popleft()]
    missing, groups = set(key), []
    for points, attempts in receipts.items():
        if attempts and missing.issuperset(points):
            missing.difference_update(points)
            groups.append(points)
            if not missing:
                return [receipts[group].popleft() for group in groups]
    return []


def matched_observations(dirty, attempts, completions, receipts, *, typed_submissions):
    """Match only source observations to the independently retained drain prefix."""
    delivered, proved, fragmented = {}, {}, 0
    for identity, (instant, count, points) in attempts.items():
        observed = current_observations(points) if typed_submissions else points
        actual = dirty.keys() & observed.items()
        completion = completions.get(identity)
        packets = consume_acknowledgements(receipts, points) if (
            count == len(points) and completion is not None and completion[1]
        ) else []
        if not packets:
            require(not actual, f"Original measured dirty delivery {identity} lacks an independent retained broker ACK")
            continue
        if not observed:
            continue
        require(all(dirty[pair] <= instant for pair in actual), "Measured delivery precedes its original commit")
        fragmented += len(packets) > 1 and bool(actual)
        proved[identity] = instant, completion[0], observed
        for pair in actual:
            require(pair not in delivered, "An original measured dirty point was delivered twice")
            delivered[pair] = str(identity)
    return delivered, proved, fragmented


def verify_dirty(output, relay, report, shape, observation, ingress, points, *, drained_ack_bytes, typed_submissions):
    """Verify the real dirty identities, ready visits and independently delivered changes."""
    target, *other = report["channels"]
    device, = [row["id"] for row in target["roster"] if row["name"] == "Modbus reference 1/1"]
    devices = {row["id"] for channel in (target, *other) for row in channel["roster"]}
    point_ids = {row["key"]: row["id"] for row in points if row["device_id"] == device}
    require(len(point_ids) == len(points) == 1000 and len(set(point_ids.values())) == 1000
            and set(point_ids) == {f"p1-0-{index}" for index in range(1000)}
            and len(devices) == shape["points"] // 1000,
            "SQLite did not retain the original dirty fixture device and point identities")
    changed_count = shape["changed"]
    changed_ids = [point_ids[f"p1-0-{index}"] for index in range(changed_count)]
    hold = read_receipt(output / "peer-hold.json")
    resources = read_receipt(output / "process-resources.json")
    require(int(resources["end"]["monotonic_ns"]) <= int(hold["requested_ns"]),
            "The fixture changed physical input before its original measured endpoint")
    generations = physical_generations(output / "channel-1-peer.jsonl", changed_count, hold, observation)
    offers, commits, builds, scans, retries, attempts, completions, replacements = parse_trace(
        output / "dirty-delivery.tsv", typed_submissions=typed_submissions)
    require(commits, "No dirty workload input reached original publication")
    first = min(row[0] for row in commits.values() if row[1] > 0 and row[2] == 0)
    start = first + observation["warmup_seconds"] * NANOSECONDS_PER_SECOND
    end = start + observation["measurement_seconds"] * NANOSECONDS_PER_SECOND
    require(max(row[0] for row in commits.values()) >= end, "Original dirty input did not cover the registered window")
    measured = {identity: row for identity, row in commits.items() if start <= row[0] < end}
    require(measured and len(measured) == len(ingress["committed_batch_ids"])
            and sum(row[1] for row in measured.values()) == ingress["accepted"]
            and all(row[2] == 0 for row in measured.values())
            and all(identity in commits for identity, at in offers.items() if start <= at < end),
            "The original offered and committed dirty batch identities disagree with ingress")
    dirty = {}
    for identity, (instant, _, _, count, values_by_point) in measured.items():
        if count == 0:
            continue
        require(identity[0] == target["id"] and count == changed_count
                and set(values_by_point) == set(changed_ids)
                and values_by_point[changed_ids[0]] in generations,
                "A measured batch changed outside the exact independent Modbus coordinates")
        first = values_by_point[changed_ids[0]]
        require(all(values_by_point[point] == first - index for index, point in enumerate(changed_ids)),
                "A dirty point does not hold its original independently offered value")
        for point, value in values_by_point.items():
            require((point, value) not in dirty, "The same physical dirty value committed twice")
            dirty[point, value] = instant
    require(dirty, "No actual offered dirty values committed")
    cutoff = relay.stat().st_size if drained_ack_bytes is None else drained_ack_bytes
    receipts, received, after_drain = broker_receipts(
        relay, "Modbus reference 1/1", point_ids, cutoff, typed_submissions=typed_submissions)
    published = {(point, value): at for identity, (at, _, _, _, entries) in commits.items()
                 if identity[0] == target["id"] for point, value in entries.items() if value is not None}
    delivered, proved, fragmented = matched_observations(
        dirty, attempts, completions, receipts, typed_submissions=typed_submissions)
    omitted = []
    for point, value in sorted(dirty.keys() - delivered.keys()):
        matched = []
        for at, pending, next_value in replacements[point, value]:
            if not (next_value < value and dirty[point, value] <= at
                    and published.get((point, next_value), at + 1) <= at):
                continue
            if pending is not None:
                if pending not in proved:
                    continue
                submitted, finished, prior = proved[pending]
                if point not in prior or not submitted <= at <= finished:
                    continue
            for delivery, (instant, _, later) in proved.items():
                newest = later.get(point)
                if newest is not None and newest <= next_value and at <= instant and (
                    dirty[point, value] < published.get((point, newest), -1) <= instant
                ):
                    matched.append((str(pending) if pending is not None else "ready", next_value, str(delivery)))
                    break
        require(matched, f"Changed point {point} value {value} has no witnessed latest-state replacement or broker ACK")
        omitted.append([point, value, *matched[0]])
    require(delivered, "The independent broker did not confirm any of the measured dirty changes")
    made = [row for row in builds if start <= row[0] < end]
    visited = [row for row in scans if start <= row[0] < end]
    retry_due = sum(start <= at < end for at in retries)
    require({row[1] for row in made if row[2]} == devices and visited
            and retry_due == 0 and all(row[2] == 0 for row in visited),
            "The original snapshot builds, ready scans or retry disposition were incomplete")
    return {
        "accepted_points": ingress["accepted"], "window_ns": end - start, "configured_points": shape["points"],
        "confirmed_dirty_points": len(delivered),
        "offered_batch_ids": [list(identity) for identity, at in offers.items() if start <= at < end],
        "committed_batch_ids": [list(identity) for identity in measured], "changed_points": len(dirty),
        "delivered_ids": [[point, value, owner] for (point, value), owner in delivered.items()],
        "superseded_ids": omitted,
        "actual_snapshot_builds": sum(row[3] for row in made), "actual_snapshot_points": sum(row[2] for row in made),
        "actual_ready_visits": sum(row[1] for row in visited), "actual_selected_points": sum(row[3] for row in visited),
        "retry_due_count": retry_due, "broker_acks": received, "broker_acks_after_drain": after_drain,
        "acknowledged_deliveries": (sum(ack for _, ack in completions.values())
                                    if drained_ack_bytes is None else len(proved)),
        "host_acknowledged_deliveries_through_shutdown": sum(ack for _, ack in completions.values()),
        "fragmented_deliveries": fragmented,
    }
