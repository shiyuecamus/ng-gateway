"""Reconcile the mapped-Modbus source, destination owner and independent Kafka records."""
from calendar import timegm
from dataclasses import dataclass, field
from datetime import datetime
from functools import lru_cache
from hashlib import sha256
import re
from struct import Struct

from check import require
from execution import MAXIMUM_LOG_BYTES

# The registered fixture admits one UInt16 device, periodically read for 25 seconds.
# Even an invalid trace may not expand into unbounded per-point history.
MAX_ROWS = 65_536
MAX_EXPANDED = 2_000_000
WIRE_POINT = Struct(">iHQQqqB")
TIME = re.compile(r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.(\d{1,9}))?(Z|[+-]\d\d:\d\d)")
STATES = {("observation", "current"): 0, ("freshness", "stale"): 1, ("freshness", "recovering"): 2}


@lru_cache(maxsize=4096)
def nanoseconds(text):
    match = TIME.fullmatch(text)
    require(match is not None, "Mapped sample has no exact timezone-aware wire timestamp")
    second, subsecond, zone = match.groups()
    instant = datetime.fromisoformat(second + zone)
    value = timegm(instant.utctimetuple()) * 1_000_000_000 + int((subsecond or "").ljust(9, "0"))
    require(0 < value < 1 << 63, "Mapped fixture timestamp exceeds the host evidence range")
    return value


@dataclass(slots=True, eq=False)
class Publication:
    activation: int
    version: int
    timestamp_ms: int
    origin: tuple | None = None
    registered: int = 0
    admitted: int = 0
    physical: int = 0
    retained: int = 0
    replaced_in_ledger: dict = field(default_factory=dict)


@dataclass(slots=True, frozen=True)
class Span:
    point: int
    slot: int
    generation: int
    value: int
    count: int
    semantic: int
    observation: int
    received: int
    changed: int
    config: int
    session: int
    predecessor: int
    state: int

    @property
    def origin(self):
        return self.config, self.session


class MappedDelivery:
    """Positive evidence for each exact selection and each skipped source revision."""

    def __init__(self, path, points):
        self.points = points
        require(type(points) is int and 0 < points <= 1000, "Unknown mapped delivery topology")
        self.roster = (1 << points) - 1
        self.history = {}
        self.source_activations = {}
        self.publications = []
        self.selections = {}
        self.admitted_owners = {}
        self.owners = {}
        self.routes = {}
        self.broker_fragments = 0
        self._read(path)

    def _read(self, path):
        require(path.stat().st_size <= MAXIMUM_LOG_BYTES,
                "Mapped delivery witness exceeds its registered limits")
        desired, last_version, point_keys = {}, {}, {}
        expanded = 0
        header, spans = None, []
        with path.open("rb") as stream:
            descriptor = stream.readline(96)
            fields = descriptor.rstrip(b"\n").split(b"\t")
            require(descriptor.endswith(b"\n") and len(fields) == 4 and fields[0] == b"mapped-delivery-v1",
                    "Missing mapped delivery owner schema")
            expected, capacity, row_size = map(int, fields[1:])
            require(0 < expected <= MAX_ROWS == capacity and 0 < row_size <= 256, "Invalid mapped witness arena")
            self.observer = {"rows": expected, "row_layout_bytes": row_size, "arena_layout_bytes": capacity * row_size}
            count = 0
            for raw in stream:
                count += 1
                require(count <= expected and raw.endswith(b"\n") and len(raw) <= 512,
                        "Incomplete or oversized mapped delivery owner row")
                kind, *fields = raw[:-1].decode("ascii").split("\t")
                numbers = tuple(map(int, fields))
                if kind == "points":
                    require(header and len(numbers) == 13, "A mapped point has no owning event")
                    span = Span(*numbers)
                    require(0 < span.count <= self.points and 0 <= span.value <= self.points - span.count
                            and 0 < span.point <= (1 << 31) - span.count and 0 <= span.slot <= (1 << 32) - span.count
                            and 0 < span.generation < 1 << 32 and 0 < span.config < 1 << 64
                            and 0 < span.session < 1 << 64 and span.observation > 0 and span.semantic > 0
                            and 0 <= span.predecessor <= span.observation and 0 < span.received < 1 << 63
                            and 0 < span.changed < 1 << 63 and span.state in (0, 1, 2),
                            "Invalid mapped point, source generation or revision")
                    expanded += span.count
                    require(expanded <= MAX_EXPANDED, "Mapped owner trace exceeds its point budget")
                    spans.append(span)
                else:
                    if header:
                        self._event(header, spans, desired, last_version, point_keys)
                    require(kind in ("publish", "admit", "select") and len(numbers) == (2 if kind == "admit" else 3)
                            and all(n > 0 for n in numbers), "Invalid mapped source or sink coordinate")
                    header, spans = (kind, *numbers), []
        require(count == expected, "Truncated mapped owner trace")
        require(header is not None, "No mapped delivery owner events")
        self._event(header, spans, desired, last_version, point_keys)
        require(self.publications and self.selections, "Missing physical input or destination selections")

    def _event(self, header, spans, desired, last_version, point_keys):
        kind, owner, axis, *clock = header
        publication = None
        if kind == "publish":
            require(axis > last_version.get(owner, 0), "Physical source version did not advance")
            last_version[owner] = axis
            publication = Publication(owner, axis, clock[0])
            self.publications.append(publication)
        fingerprint = sha256() if kind == "select" else None
        seen, count, head, selection_origin = 0, 0, None, None
        for span in spans:
            for offset in range(span.count):
                point, slot, value = span.point + offset, span.slot + offset, span.value + offset
                bit = 1 << value
                require(not seen & bit, "Repeated point in a mapped source or sink event")
                seen |= bit
                count += 1
                key = (span.origin, slot, span.generation)
                require(point_keys.setdefault(key, (point, value)) == (point, value),
                        "A mapped point slot changed business identity")
                if publication is not None:
                    require(self.source_activations.setdefault(span.origin, publication.activation) == publication.activation
                            and len(self.source_activations) <= 2, "Unexpected source activation in the two-route fixture")
                    history = self.history.setdefault(key, {})
                    require(len(self.history) <= 2 * self.points, "Physical source changed its registered point roster")
                    predecessor = next(reversed(history), 0)
                    require(span.state == 0 and span.observation not in history and span.predecessor == predecessor
                            and (predecessor == 0 or span.observation == predecessor + 1),
                            "Missing, reordered or duplicate authoritative point revision")
                    require(publication.origin in (None, span.origin), "A physical publication crossed source epochs")
                    publication.origin = span.origin
                    publication.registered |= bit
                    history[span.observation] = (publication, span)
                    continue
                history = self.history.get(key, {})
                require(span.observation in history, "Destination selected a point revision never published at source")
                source, committed = history[span.observation]
                require(span.received == committed.received and
                        ((span.state == 0 and span.semantic == committed.semantic and span.changed == committed.changed)
                         or (span.state != 0 and span.semantic >= committed.semantic and span.changed >= committed.changed)),
                        "Destination lost original physical or semantic sample evidence")
                sink_key = ((owner, axis), key)
                previous = desired.get(sink_key)
                state = (source, span.observation, span.semantic, span.state, span.changed)
                if kind == "admit":
                    require(self.admitted_owners.setdefault(span.origin, (owner, axis)) == (owner, axis)
                            and span.predecessor == (previous[1] if previous else 0),
                            "Missing the actual destination predecessor at point replacement")
                    if previous and previous[0] is not source:
                        require(source.version > previous[0].version, "The sink installed an older desired observation")
                        if not (previous[0].physical | previous[0].retained) & bit:
                            previous[0].replaced_in_ledger[value] = (owner, axis, source.version, span.observation)
                    desired[sink_key] = state
                    source.admitted |= bit
                else:
                    require(previous == state, "A native attempt bypassed the sink's admitted latest point")
                    require(selection_origin in (None, span.origin), "One native attempt crossed source epochs")
                    selection_origin = span.origin
                    if head is None:
                        head = point
                    fingerprint.update(WIRE_POINT.pack(point, value, span.config, span.session,
                                                       span.received, span.changed, span.state))
                    if span.state == 0:
                        require(not source.physical & bit, "A healthy mapped run submitted a physical point twice")
                        source.physical |= bit
                    else:
                        source.retained |= bit
        if publication is not None:
            require(publication.registered == self.roster, "Physical collection did not commit the registered device")
        elif kind == "select":
            require(count > 0, "Empty native mapped selection")
            identity = (clock[0], head, count, fingerprint.digest())
            require(identity not in self.selections, "Reused mapped destination selection")
            self.selections[identity] = ((owner, axis), selection_origin)

    def broker(self, route, timestamp, values):
        """Match every ordered physical point and its source evidence before accepting a broker record."""
        fingerprint = sha256()
        for sample in values:
            origin = sample["origin"]
            state = STATES.get((sample["updateKind"], sample["freshness"]))
            require(state is not None and origin["sourceId"] is None and origin["sourceEpoch"] is None
                    and type(sample["valueType"]) is int and sample["valueType"] == 4 and sample["pointKey"] == f"p1-0-{sample['value']}",
                    "Mapped broker record changed its configured UInt16 input or generation")
            expected_time = ({"time": sample["receivedTime"], "origin": "gatewayReceived",
                              "fallback": {"kind": "unavailable", "status": "notProvided"}} if state == 0 else
                             {"time": sample["stateChangedAt"], "origin": "gatewayStateChanged", "fallback": None})
            require(sample["sourceQuality"] == {"validity": "unknown", "raw": None, "test": None}
                    and sample["sourceTime"] is None and sample["sourceTimeStatus"] == "notProvided"
                    and sample["timeQuality"] is None and sample["protocolTime"] is None
                    and sample["dataTime"] == expected_time, "Mapped broker changed physical quality or time evidence")
            config, session = int(origin["configEpoch"]), int(origin["sessionEpoch"])
            require(origin["configEpoch"] == str(config) and origin["sessionEpoch"] == str(session)
                    and 0 < config < 1 << 64 and 0 < session < 1 << 64 and type(sample["pointId"]) is int
                    and 0 < sample["pointId"] < 1 << 31,
                    "Mapped broker point or generation exceeds its host representation")
            fingerprint.update(WIRE_POINT.pack(sample["pointId"], sample["value"], config, session, nanoseconds(sample["receivedTime"]),
                                               nanoseconds(sample["stateChangedAt"]), state))
        identity = (timestamp, values[0]["pointId"], len(values), fingerprint.digest())
        require(identity in self.selections,
                f"Kafka route {route} did not preserve an exact host selection at {timestamp}, "
                f"first point {values[0]['pointId']}, {len(values)} samples")
        owner, origin = self.selections.pop(identity)
        require(self.owners.setdefault(owner, route) == route and self.routes.setdefault(origin, route) == route,
                "Kafka delivered a selection under a different route or source incarnation")
        self.broker_fragments += 1

    def finish(self):
        require(not self.selections, "A selected native mapped fragment never reached Kafka")
        require(set(self.routes.values()) == {"a", "b"} and len(self.routes) == 2,
                "The original physical route epochs were not both observed at Kafka")
        totals = {route: dict(published_points=0, broker_physical_points=0, broker_retained_points=0,
                              superseded_at_source=0, superseded_in_ledger=0, final_points=0,
                              complete_publications=0, physical_publications=0) for route in ("a", "b")}
        replacements = {route: sha256() for route in totals}
        endpoints = {route: sha256() for route in totals}
        for (origin, slot, generation), history in sorted(self.history.items()):
            require(origin in self.routes, "A committed source incarnation never reached Kafka")
            route = self.routes[origin]
            row = totals[route]
            successor, readback = None, None
            for publication, span in reversed(history.values()):
                value = span.value + slot - span.slot
                bit = 1 << value
                row["published_points"] += 1
                if publication.physical & bit:
                    row["broker_physical_points"] += 1
                    readback = (publication.version, span.observation, span.received, "physical")
                elif publication.retained & bit:
                    row["broker_retained_points"] += 1
                    readback = (publication.version, span.observation, span.received, "retained")
                else:
                    require(readback is not None and successor is not None,
                            f"Kafka route {route} lost the final revision of register {value}")
                    owner_edge = publication.replaced_in_ledger.get(value)
                    if publication.admitted & bit:
                        require(owner_edge is not None,
                                f"Register {value} left its sink without a verified replacement")
                        row["superseded_in_ledger"] += 1
                    else:
                        row["superseded_at_source"] += 1
                    proof = (slot, generation, value, *origin, publication.version, span.observation,
                             span.received, *successor, owner_edge, *readback)
                    replacements[route].update((repr(proof) + "\n").encode("ascii"))
                    examples = row.setdefault("replacement_examples", {})
                    if len(examples) < 4:
                        examples[str(len(examples)+1)] = {"register": value, "slot": slot, "generation": generation,
                            "config": origin[0], "session": origin[1], "source_revision": span.observation,
                            "next_source_revision": successor[1], "broker_revision": readback[1],
                            "owner": "sink" if owner_edge else "source", "broker_evidence": readback[3],
                            **({"sink_instance": owner_edge[0], "route_generation": owner_edge[1],
                                "sink_successor_revision": owner_edge[3]} if owner_edge else {})}
                if successor is None:
                    row["final_points"] += 1
                    endpoints[route].update((repr((slot, generation, value, *origin, *readback)) + "\n").encode("ascii"))
                successor = (publication.version, span.observation, span.received)
        for publication in self.publications:
            row = totals[self.routes[publication.origin]]
            row["physical_publications"] += 1
            row["complete_publications"] += publication.physical == self.roster
            row["final_source_version"] = publication.version
            row["final_source_timestamp_ms"] = publication.timestamp_ms
        for route, row in totals.items():
            row["replacement_sha256"] = replacements[route].hexdigest()
            row["final_readback_sha256"] = endpoints[route].hexdigest()
            require(row["final_points"] == self.points and row["complete_publications"] > 0
                    and row["published_points"] == sum(row[field] for field in
                        ("broker_physical_points", "broker_retained_points", "superseded_at_source", "superseded_in_ledger")),
                    f"Kafka route {route} lacks complete, independent latest delivery coverage")
        return {"routes": totals, "broker_fragments": self.broker_fragments, "observer": self.observer}
