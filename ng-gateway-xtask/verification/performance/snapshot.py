"""Reconcile the real atomic publication, authorized readers and retained snapshot owner."""

from collections import defaultdict

from check import require
from execution import MAXIMUM_LOG_BYTES
from performance.monitor import monitor_trace

SECOND = 1_000_000_000
POINTS = 100
DEVICES = ("snapshot-first", "snapshot-second")


def actual_publications(path, devices, physical):
    """Each successful actual commit contains both values from one independent Modbus reply."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized snapshot publication trace")
    groups, identities, points = [], set(), {}
    values = {device: {} for device in devices}
    previous = -1
    with path.open() as stream:
        for line in stream:
            require(line.endswith("\n"), "Incomplete original snapshot publication")
            at, config, session, attempt, count, first, first_point, a, second, second_point, b = map(
                int, line.rstrip("\n").split("\t"))
            key = config, session, attempt
            pair = {first: (first_point, a), second: (second_point, b)}
            require(at > previous and min(key) > 0 and key not in identities and set(pair) == set(devices)
                    and count == POINTS and first_point != second_point and min(first_point, second_point) > 0,
                    "The actual snapshot commit did not cover two distinct devices under one attempt")
            require(pair[devices[0]][1] in physical and pair[devices[1]][1] == pair[devices[0]][1] - 50,
                    "Snapshot devices did not use the same complete original Modbus reply")
            previous = at
            for device, (point, value) in pair.items():
                require(points.setdefault(device, point) == point and value not in values[device],
                        "The actual published point identity or physical generation was repeated")
                values[device][value] = (key, at)
            identities.add(key)
            groups.append((at, pair))
    require(groups, "No actual two-device snapshot was published")
    return groups, points, values


def reader_events(path, devices, points, values, role):
    """Read actual clone and lease counters and confirm retention across newer physical values."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized snapshot reader trace")
    output = defaultdict(list)
    held = []
    previous = -1
    shared = role == "candidate"
    with path.open() as stream:
        if shared:
            require(stream.readline() == "ng-gateway.snapshot-reader.v3\n",
                    "Missing the current host allocator and version lease snapshot schema")
        for line in stream:
            require(line.endswith("\n"), "Incomplete snapshot reader observation")
            stage, *fields = line.rstrip("\n").split("\t")
            at, reader, device, point, value, revision, *cost = map(int, fields)
            require(at >= previous and 0 <= reader < len(devices) and device == devices[reader]
                    and point == points[device] and value in values[device] and revision > 0,
                    "Snapshot reader did not retain its actual authorized publication")
            previous = at
            row = {"at": at, "device": device, "point": point, "value": value, "revision": revision}
            if shared:
                requests, allocated, view_bytes, root_bytes, sample_bytes, inspected = cost
                require(requests >= 1 and allocated >= view_bytes > 0 and root_bytes > 0
                        and sample_bytes > view_bytes and 1 <= inspected <= POINTS // len(devices),
                        "Invalid measured reader allocation, immutable version charge or sampled slot count")
                row.update(acquisition_allocations=requests, acquisition_bytes=allocated, view_bytes=view_bytes,
                           version_header_lease_bytes=root_bytes, sample_layout_bytes=sample_bytes,
                           probe_visits=inspected)
            else:
                clones, copy_bytes, retained = cost
                require((clones == 0) == (copy_bytes == 0) and copy_bytes >= clones and retained == 0
                        and clones == (0 if stage == "read" else POINTS // len(devices)),
                        "Frozen reader clone trace differs from the qualified physical read or held vector")
                row.update(clones=clones, copy_bytes=copy_bytes, retained_bytes=retained)
            if stage == "read":
                output[reader].append(row)
            else:
                require(reader == 0 and stage in {"hold", "held", "release"},
                        "A different owner claimed the isolated retained reader or its final retirement")
                held.append((stage, row))
    require(output.keys() == set(range(len(devices))) and len(held) >= 3
            and held[0][0] == "hold" and held[-1][0] == "release"
            and all(stage == "held" for stage, _ in held[1:-1]),
            "Missing the original retained reader or its actual release")
    origin, release = held[0][1], held[-1][1]
    require(all({k: v for k, v in row.items() if k != "at"} ==
                {k: v for k, v in origin.items() if k != "at"} for _, row in held),
            "An old reader changed after publication or lost the original backing owner")
    advanced = {row["value"] for row in output[0]
                if origin["at"] <= row["at"] < release["at"]
                and values[devices[0]][row["value"]][1] > values[devices[0]][origin["value"]][1]}
    require(advanced and release["at"] > origin["at"],
            "The original retained sample was never read concurrently with real later publications")
    retained = {k: v for k, v in origin.items() if k not in {"at", "device", "point", "revision"}}
    retained.update(held_ns=release["at"] - origin["at"], newer_publications=len(advanced))
    retained["version" if shared else "revision_ms"] = origin["revision"]
    return output, retained


def verify_snapshots(output, clients, devices, physical, observation, ingress, role):
    """Use both actual process boundaries, with no inferred serialized client observations."""
    groups, points, values = actual_publications(output / "snapshot-publications.tsv", devices, physical)
    reads, retained = reader_events(output / "snapshot-readers.tsv", devices, points, values, role)
    encoded, _ = monitor_trace(output / "monitor-transport.tsv", len(devices))
    require(len(clients) == len(devices), "An authorized concurrent reader was missing")
    warm = observation["warmup_seconds"] * SECOND
    window = observation["measurement_seconds"] * SECOND
    start = groups[0][0] + warm
    end = start + window
    require(groups[-1][0] >= end and retained["held_ns"] >= window,
            "Concurrent readers and the retained snapshot did not cover the registered window")
    measured = [pair for at, pair in groups if start <= at < end]
    require(measured and ingress["accepted"] > 0 and ingress["failed"] == 0
            and ingress.get("committed_batch_ids") and ingress["accepted"] % POINTS == 0,
            "The original published group sequence did not cover the actual throughput window")
    results = []
    for reader, client in enumerate(clients):
        device = devices[reader]
        bodies = client["batches"]
        require(client["number"] == reader and client["id"] == f"foundation-{reader}"
                and client["subscribed"] is True and client["unsubscribed"] is True
                and client["error"] is None and client["close"] == 1000
                and len(bodies) == len(encoded[reader]) and client["sequence"] == str(len(bodies)),
                "The actual monitor did not receive every body and close normally")
        for seq, body in enumerate(bodies, 1):
            sent = encoded[reader][seq]
            require(body["sequence"] == str(seq) and sent["bytes"] == body["bytes"]
                    and sent.get("ack", -1) >= sent["at"],
                    "The snapshot body size or client ACK differs from its actual encoded sequence")
        require([body["value"] for body in bodies if body["value"] is not None] ==
                [row["value"] for row in reads[reader]],
                "The concurrent monitor read different values than its actual published snapshots")
        in_window = {pair[device][1] for pair in measured}
        observed = [row for row in reads[reader] if row["value"] in in_window]
        require(observed and len({row["value"] for row in observed}) >= 2,
                "An actual concurrent reader did not observe multiple measured revisions")
        stats = {"reader": reader, "device": device, "bodies": len(observed),
                 "unique_revisions": len({row["revision"] for row in observed})}
        if role == "candidate":
            require(all(row["acquisition_allocations"] == 1 and row["acquisition_bytes"] == row["view_bytes"]
                        for row in observed),
                    "Steady observation allocated storage beyond its fixed shared view")
            stats.update(acquisition_allocations=sum(row["acquisition_allocations"] for row in observed),
                         acquisition_allocated_bytes=sum(row["acquisition_bytes"] for row in observed),
                         peak_version_header_lease_bytes=max(row["version_header_lease_bytes"] for row in observed),
                         probe_visits=sum(row["probe_visits"] for row in observed))
        else:
            stats.update(point_clones=sum(row["clones"] for row in observed),
                         inline_cloned_bytes=sum(row["copy_bytes"] for row in observed),
                         peak_retained_bytes=max(row["retained_bytes"] for row in observed))
        results.append(stats)
    return {"accepted_points": ingress["accepted"], "window_ns": window, "published_groups": len(measured),
            "readers": results, "retained_reader": retained}
