"""Correlate the actual monitor publication, encoded body, and authenticated client ACK."""

from collections import defaultdict
from pathlib import Path

from check import require
from execution import MAXIMUM_LOG_BYTES
from performance.ingress import distribution

SECOND = 1_000_000_000


def monitor_trace(path: Path, clients: int):
    """Reconcile the true server sequence and transport terminal for every selected connection."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized monitor observation")
    admissions, encoded, closed = {}, defaultdict(dict), {}
    previous = {}
    with path.open() as stream:
        for line in stream:
            require(line.endswith("\n"), "Incomplete monitor observation row")
            kind, timestamp, *fields = line.rstrip("\n").split("\t")
            at = int(timestamp)
            client, instance, credential = map(int, fields[:3])
            require(at >= previous.get(client, 0), "The actual monitor client sequence went backwards")
            previous[client] = at
            require(0 <= client < clients and instance > 0 and credential >= 0 and client not in closed,
                    "The monitor transport trace names an unexpected authorized client")
            arm = (instance, credential)
            if kind == "subscribed":
                require(len(fields) == 3 and client not in admissions, "An actual subscription lost its identity")
                admissions[client] = arm
                continue
            require(admissions.get(client) == arm, "Transport result belongs to another subscription generation")
            sequence = int(fields[3])
            results = encoded[client]
            if kind == "encoded":
                messages, size, capacity = map(int, fields[4:])
                require(sequence == len(results) + 1 and messages == 1 and 0 < size <= capacity,
                        "Missing or oversized encoded body for the actual monitor sequence")
                results[sequence] = {"at": at, "bytes": size, "capacity": capacity}
            elif kind == "acked":
                require(len(fields) == 4 and sequence in results and "ack" not in results[sequence],
                        "The server did not match one original acknowledgement")
                results[sequence]["ack"] = at
            else:
                require(kind == "closed" and sequence == len(results) and fields[4:] == ["false", "true"],
                        "An actual monitor transport did not close and retire normally")
                closed[client] = at
    require(admissions.keys() == encoded.keys() == closed.keys() == set(range(clients))
            and len({instance for instance, _ in admissions.values()}) == clients,
            "The real monitor trace omitted a publication, authorized client, or transport retirement")
    return encoded, admissions


def monitor_window(trace, readers, stimuli, ingress, observation):
    """Pair every authenticated receipt with the original body and accepted physical values."""
    encoded, admissions = monitor_trace(trace, len(readers))
    duration = observation["measurement_seconds"] * SECOND
    if not readers:
        return {"accepted_points": ingress["accepted"], "window_ns": duration,
                "published_points": ingress["accepted"], "clients": []}
    require(all(reader["batches"] and any(batch["value"] is not None for batch in reader["batches"])
                for reader in readers), "Every monitor must receive an actual published value")
    first = min(encoded[client][index]["at"] for client, reader in enumerate(readers)
                for index, batch in enumerate(reader["batches"], 1) if batch["value"] is not None)
    begin = first + observation["warmup_seconds"] * SECOND
    end = begin + duration
    clients = []
    for number, reader in enumerate(readers):
        actual = encoded[number]
        require(reader["number"] == number and reader["id"] == f"foundation-{number}"
                and reader["subscribed"] is True and reader["unsubscribed"] is True
                and reader["error"] is None and reader["close"] == 1000
                and reader["sequence"] == str(len(actual)) and len(reader["batches"]) == len(actual)
                and actual[len(actual)]["at"] >= end,
                "An independent authorized reader did not receive every original sequence through the full window")
        previous_receive, body_bytes, allocated_capacity = 0, 0, 0
        acknowledgements, received_values = [], set()
        for sequence, batch in enumerate(reader["batches"], 1):
            server = actual[sequence]
            now = int(batch["received_ns"])
            require(batch["sequence"] == str(sequence) and batch["bytes"] == server["bytes"]
                    and now >= previous_receive and server.get("ack", -1) >= server["at"],
                    "Independent client bytes or ACK do not match their original encoded sequence")
            previous_receive = now
            value = batch["value"]
            require(value is None or value in stimuli, "An authorized payload has no independent physical input")
            if begin <= server["at"] < end:
                require(value is not None, "The measured monitor body omitted its actual point sample")
                body_bytes += server["bytes"]
                allocated_capacity += server["capacity"]
                acknowledgements.append(server["ack"] - server["at"])
                received_values.add(value)
        require(received_values, "An original monitor did not receive a measured register value")
        clients.append({"client": number, "generation": admissions[number][0], "accepted": len(acknowledgements),
                        "distinct_values": len(received_values), "encoded_body_bytes": body_bytes,
                        "encoded_body_capacity": allocated_capacity, "ack_ns": distribution(acknowledgements),
                        "disconnects": 0})
    return {"accepted_points": sum(item["accepted"] for item in clients), "window_ns": duration,
            "published_points": ingress["accepted"], "clients": clients}
