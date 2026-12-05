"""Recompute delivery and slow-sink observations from actual process and peer records."""

from bisect import bisect_left
from collections import defaultdict
from hashlib import sha256
import json
from uuid import UUID

from check import require, unique_object
from execution import MAXIMUM_LOG_BYTES
from performance.ingress import distribution

METER = "slow-sink-meter"
REGISTER = "slow-sink-register"
SECOND = 1_000_000_000


def actor_attempts(path, apps):
    """Reconcile submissions and actual final delivery confirmations for the installed owners."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized original delivery trace")
    pending, completed, observed = {}, defaultdict(list), set()
    previous = 0
    with path.open() as stream:
        for line in stream:
            fields = line.rstrip("\n").split("\t")
            require(line.endswith("\n") and len(fields) in (8, 11), "Incomplete delivery trace row")
            event, clock, app, identity, *detail = fields
            now, app = int(clock), int(app)
            identity = UUID(identity)
            require(app in apps and now >= previous, "Delivery row names another owner or goes back in time")
            previous = now
            counts = tuple(map(int, detail[-3:]))
            require(all(count >= 0 for count in counts), "Negative count in original delivery state")
            if event == "submit":
                require(len(detail) == 7 and identity not in observed, "Repeated original delivery attempt")
                observed.add(identity)
                device, value, wall_ms = map(int, detail[:3])
                require(device > 0 and 0 <= value <= 65535 and wall_ms > 0, "Invalid original telemetry attempt")
                kind = detail[3]
                require(kind in {"observation", "freshness"}, "Invalid original sample kind")
                pending[identity] = (app, device, value, kind, now, counts)
            else:
                require(event == "complete" and len(detail) == 4 and identity in pending,
                        "Delivery result does not name an active original attempt")
                owner, device, value, kind, submitted, original = pending.pop(identity)
                require(owner == app and now >= submitted and detail[0] == "broker_ack",
                        f"Delivery {identity} did not complete at the broker acknowledgement boundary")
                completed[app].append({"attempt": str(identity), "device": device, "value": value, "kind": kind,
                                       "submitted_ns": submitted, "completed_ns": now,
                                       "submitted_counts": original, "completed_counts": counts})
    require(not pending and completed.keys() == apps, "Some installed workers did not finish their original attempts")
    return completed


def physical_stimuli(path, *, registers=1):
    """Read the independent Modbus response that changed the real selected holding register."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized physical register trace")
    stimuli = {}
    with path.open() as stream:
        require(json.loads(stream.readline())["library"] == "3.2.0", "Unexpected original Modbus peer")
        reads, final, previous = 0, None, -1
        for line in stream:
            final = json.loads(line, object_pairs_hook=unique_object)
            if "function" not in final:
                continue
            reads += 1
            require(final["function"] == 3 and final["unit"] == 1 and final["address"] == 0
                    and final["quantityOrValue"] == registers and final["reads"] == reads
                    and final["generation"] == reads and final["changedRegisters"] == registers
                    and final["firstValue"] == 65535 - reads and type(final["atNs"]) is int
                    and final["atNs"] > previous,
                    "Independent Modbus response did not contain the registered original generation")
            previous = final["atNs"]
            stimuli[final["firstValue"]] = final["atNs"]
    require(stimuli and final is not None and final["active"] == 0 and final["writes"] == 0
            and final["reads"] == len(stimuli), "The original Modbus peer did not drain or retain its complete trace")
    return stimuli


def independent_receipts(path, lane, delay_ms):
    """Read the original serialized message and the independently forwarded PUBACK."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized independent MQTT trace")
    rows, packets = {}, set()
    with path.open() as stream:
        for line in stream:
            require(line.endswith("\n"), "Incomplete independent MQTT acknowledgement")
            row = json.loads(line, object_pairs_hook=unique_object)
            key = row["connection"], row["packet"], row["sent_ns"]
            require(row["lane"] == lane and key not in packets
                    and 0 < row["packet"] <= 65535 and 0 <= row["sent_ns"] <= row["broker_ack_ns"]
                    and row["ack_ns"] - row["broker_ack_ns"] >= delay_ms * 1_000_000,
                    "The independent destination did not witness the original delivery or required delay")
            packets.add(key)
            payload = row.pop("payload")
            frame = json.loads(payload, object_pairs_hook=unique_object)
            require(set(frame) == {METER} and len(frame[METER]) == 1,
                    "Independent MQTT client received another device's payload")
            data, = frame[METER]
            require(set(data["values"]) == {REGISTER}, "An unrelated point was added to the mapped payload")
            sample = data["values"][REGISTER]
            value, kind = sample["value"], sample["updateKind"]
            require(type(value) is int and 0 <= value <= 65535 and (value, kind) not in rows
                    and (kind, sample["freshness"]) in {("observation", "current"), ("freshness", "recovering")},
                    "The original sink accepted an invalid or repeated physical input")
            body = payload.encode()
            rows[value, kind] = {**row, "encoded_bytes": len(body), "payload_sha256": sha256(body).hexdigest()}
    require(rows, "The independent destination did not acknowledge any telemetry payload")
    return rows


def witnessed_replacements(stimuli, attempts, missed, dispatched):
    """Require an occupied attempt and a later delivery for any partial fan-out."""
    values = sorted(attempts, key=stimuli.__getitem__)
    timestamps = [stimuli[value] for value in values]
    witnesses = []
    for value in sorted(missed, key=stimuli.__getitem__):
        position = bisect_left(timestamps, stimuli[value])
        require(0 < position < len(values), f"No preceding and later actual dispatch for omitted input {value}")
        previous = attempts[values[position - 1]]
        latest = attempts[values[position]]
        # All Gateway actor rows in one run use the same recorder clock. The
        # independent Modbus peer establishes generation order on its own clock.
        overlapping = [row["attempt"] for row in dispatched[value]
                       if previous["submitted_ns"] <= row["submitted_ns"] <= previous["completed_ns"]]
        require(overlapping, f"No occupied attempt accounts for omitted input {value}")
        witnesses.append({"value": value, "pending_attempt": previous["attempt"],
                          "concurrent_attempts": overlapping, "later_attempt": latest["attempt"]})
    return witnesses


def delivery_rows(attempts, brokers, stimuli, device, warm_seconds, duration_seconds, delay_ms):
    """Match actual typed attempts and broker payloads before computing a comparable window."""
    source_times = sorted(stimuli[value] for value, kind in brokers[0] if kind == "observation")
    require(source_times, "The normal route did not receive a physical observation")
    start = source_times[0] + warm_seconds * SECOND
    window = duration_seconds * SECOND
    offered = {value for value, at in stimuli.items() if start <= at < start + window}
    selected = [offered & {value for value, kind in broker if kind == "observation"} for broker in brokers]
    accepted = selected[0] if delay_ms else set.intersection(*selected)
    confirmed = set.union(*selected)
    require(source_times[-1] >= start + window and accepted and all(selected),
            "The real physical input did not cover the complete delivery measurement window")
    observations, bodies = [], defaultdict(set)
    after_window = []
    dispatched = defaultdict(list)
    for owner in attempts:
        for attempt in owner:
            if attempt["kind"] == "observation":
                dispatched[attempt["value"]].append(attempt)
    for lane, (actor, broker) in enumerate(zip(attempts, brokers, strict=True)):
        require(len(actor) == len(broker)
                and {(row["value"], row["kind"]) for row in actor} == broker.keys()
                and all(row["device"] == device and row["value"] in stimuli for row in actor),
                "Original actor confirmations and independent payloads do not identify the same physical input")
        for key, record in broker.items():
            bodies[key].add(record["payload_sha256"])
        after_window.append({value for value, kind in broker
                             if kind == "observation" and stimuli[value] >= start + window})
        last_acknowledged = next(reversed(broker))[0]
        actor = {row["value"]: row for row in actor if row["kind"] == "observation"}
        broker = {value: row for (value, kind), row in broker.items() if kind == "observation"}
        ids = selected[lane]
        omitted = confirmed - ids
        witnessed = witnessed_replacements(stimuli, actor, omitted, dispatched) if not delay_ms or lane == 0 else []
        retained_counts = [counts for value in ids
                           for counts in (actor[value]["submitted_counts"], actor[value]["completed_counts"])]
        peaks = dict(zip(("inflight", "queued_events", "mailbox"), map(max, zip(*retained_counts, strict=True)),
                         strict=True))
        observations.append({"lane": lane, "accepted": len(ids), "peaks": peaks,
                             "omitted_input_values": sorted(omitted, reverse=True),
                             "witnessed_replacements": witnessed,
                             "last_acknowledged_input": last_acknowledged,
                             "encoded_bytes": sum(broker[value]["encoded_bytes"] for value in ids),
                             "delivery_ns": distribution([actor[value]["completed_ns"] - actor[value]["submitted_ns"]
                                                          for value in ids]),
                             "ack_ns": distribution([broker[value]["ack_ns"] - broker[value]["sent_ns"]
                                                     for value in ids])})
    require(all(len(hashes) == 1 for hashes in bodies.values()), "Identical physical batches encoded differently by route")
    reached = set.intersection(*after_window)
    require(reached, "The destinations did not confirm a shared physical observation after the measured window")
    checkpoint = max(reached, key=stimuli.__getitem__)
    require(all(stimuli[row["last_acknowledged_input"]] >= stimuli[checkpoint] for row in observations),
            "A destination regressed behind the shared post-window observation")
    if delay_ms:
        fast = sorted(brokers[0][value, "observation"]["ack_ns"] for value in selected[0])
        slow = [brokers[1][value, "observation"] for value in selected[1]]
        concurrent = sum(any(row["broker_ack_ns"] <= at < row["ack_ns"] for at in fast) for row in slow)
        require(concurrent > 0, "The normal destination did not make progress during a slow acknowledgement")
    else:
        concurrent = None
    return {"accepted_points": len(accepted), "offered_points": len(offered), "window_ns": window,
            "undelivered_input_values": sorted(offered - confirmed, reverse=True),
            "post_window_confirmed_input": checkpoint,
            "destinations": observations,
            "slow_windows_with_fast_ack": concurrent}
