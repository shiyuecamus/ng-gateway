"""Verify collection identities at the actual dynamic call, publication and release."""

from check import require
from execution import MAXIMUM_LOG_BYTES
from performance.ingress import NANOSECONDS_PER_SECOND, distribution

SCHEMA = {"entry": 2, "receive": 6, "commit": 2, "release": 1}


def actual_boundaries(path, role, points, observation, ingress, *, installed=False):
    """Recover the measured collection window from the original publication instants."""
    require(path.stat().st_size <= MAXIMUM_LOG_BYTES, "Oversized original dynamic collection trace")
    attempts = {}
    with path.open() as stream:
        for number, line in enumerate(stream, 1):
            event, *fields = line.rstrip("\n").split("\t")
            require(event in SCHEMA and len(fields) == 4 + SCHEMA[event] and line.endswith("\n")
                    and number <= 32_768 and all(0 < len(field) <= 20 and field.isascii() and field.isdecimal()
                                                 for field in fields),
                    f"Malformed original dynamic collection event at row {number}")
            instant, config, session, attempt, *payload = map(int, fields)
            identity = config, session, attempt
            events = attempts.setdefault(identity, {})
            require(min(identity) > 0 and event not in events,
                    "Repeated or absent original dynamic collection identity")
            events[event] = instant, payload
    require(all("entry" in events and ("receive" not in events or "release" in events)
                for events in attempts.values()), "The original dynamic collection withheld a returned owner")
    commits = sorted((events["commit"][0], identity) for identity, events in attempts.items() if "commit" in events)
    require(commits, "No actual dynamic collection reached publication")
    window = (commits[0][0] + observation["warmup_seconds"] * NANOSECONDS_PER_SECOND,
              commits[0][0] + (observation["warmup_seconds"] + observation["measurement_seconds"])
              * NANOSECONDS_PER_SECOND)
    measured = [identity for instant, identity in commits if window[0] <= instant < window[1]]
    require(measured and commits[-1][0] >= window[1] and len(measured) * points == ingress["accepted"]
            and len(measured) == len(ingress["committed_batch_ids"]),
            "The original ABI observations disagree with the measured host collection window")
    discarded = 0
    for events in attempts.values():
        release = events.get("release")
        if release is None or release[1] == [0]:
            continue
        # The Rust trait consumes its outcome before returning the ingress disposition.
        # The C role records the status of the original image's release callback.
        receive = events.get("receive")
        require(not installed and role == "baseline" and release[1] == [1] and "commit" not in events and receive is not None
                and (receive[0] <= release[0] < window[0] or window[1] <= receive[0] <= release[0]),
                "The original dynamic collection refused release or lost a measured disposition")
        discarded += 1
    entered, callbacks, byte_costs = [], [], []
    for identity in measured:
        events = attempts[identity]
        require(events.keys() == SCHEMA.keys(), f"Missing original ABI or retirement boundary for {identity}")
        entry, receive, commit, release = (events[event] for event in SCHEMA)
        duration, status = entry[1]
        callback_ns, receiver_calls, envelopes, count, lease, copied = receive[1]
        require(entry[0] <= receive[0] <= commit[0] <= release[0] and duration > 0 and status == 0
                and envelopes == 1 and count == points and lease > 0 and commit[1] == [points, points],
                f"The actual original batch or receiving lease differs for {identity}")
        if installed or role == "candidate":
            minimum_copy = 0 if installed else 1
            require(receiver_calls == 1 and callback_ns > 0 and minimum_copy <= copied <= lease,
                    f"The loaded C image did not supply the actual retained host batch for {identity}")
            callbacks.append(callback_ns)
        else:
            require(receiver_calls == callback_ns == copied == 0,
                    f"The original Rust trait unexpectedly reports C callbacks for {identity}")
        entered.append(duration)
        byte_costs.append((lease, copied))
    require(sum(copied for _, copied in byte_costs) == ingress["point_key_copy_bytes"],
            "Native boundary and original ingress report different point-key copies")
    return {
        "accepted_points": ingress["accepted"],
        "window_ns": window[1] - window[0],
        "batch_and_lease_ids": [list(identity) for identity in measured],
        "entry": {"count": len(entered), **distribution(entered)},
        "visitor": {"count": len(callbacks), **(distribution(callbacks) if callbacks else {})},
        "retirements": len(measured),
        "discarded_legacy_outcomes_outside_window": discarded,
        "retained_sample_bytes": sum(lease for lease, _ in byte_costs),
        "copied_key_bytes": sum(copied for _, copied in byte_costs),
    }
