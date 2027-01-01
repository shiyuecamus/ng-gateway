#!/usr/bin/env python3
"""Independent pyasn1 0.6.5 alias peer around the pinned engineering publisher.

Run outside production: --peer-bin <engineering-test-peer> --port <loopback port>.
The original publisher supplies every actual type and value. This test peer
replaces variable type bodies with VMD -> domain -> association aliases and
serves those definitions itself, using an independent BER engine. It changes
no reference-stack source and makes no industrial-device conformance claim.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import selectors
import signal
import socket
import subprocess
import sys
import threading

import pyasn1
from pyasn1.codec.ber import decoder, encoder
from pyasn1.type import char, namedtype, tag, univ


def context(number, constructed=False):
    """Build a context-specific MMS tag for an untagged choice or service envelope."""
    shape = tag.tagFormatConstructed if constructed else tag.tagFormatSimple
    return tag.Tag(tag.tagClassContext, shape, number)


def implicit(value, number, cls=tag.tagClassContext):
    """Keep schema tags explicit and independent of the product implementation."""
    return value.subtype(implicitTag=tag.Tag(cls, value.tagSet[-1].tagFormat, number))


def explicit(value, number):
    """Tag an opaque embedded ASN.1 value without decoding its actual type body."""
    return value.subtype(explicitTag=context(number, True))


# These live message shapes are intentionally independent of the offline vector generator.
class DomainName(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("domain", char.VisibleString()),
        namedtype.NamedType("item", char.VisibleString()),
    )


class ObjectName(univ.Choice):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("vmd", implicit(char.VisibleString(), 0)),
        namedtype.NamedType("domain", implicit(DomainName(), 1)),
        namedtype.NamedType("association", implicit(char.VisibleString(), 2)),
    )


class TypeSpecification(univ.Choice):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("named", explicit(ObjectName(), 0)),
        namedtype.NamedType("unsigned", implicit(univ.Integer(), 6)),
        namedtype.NamedType("boolean", implicit(univ.Null(), 3)),
    )


class Request(univ.Sequence):
    """GetNamedTypeAttributes uses a constructed tag even for a simple name."""

    tagSet = univ.Sequence.tagSet.tagImplicitly(context(0, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("invoke", univ.Integer()),
        namedtype.NamedType("name", ObjectName().subtype(implicitTag=context(15, True))),
    )


class InitiateDetail(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("version", implicit(univ.Integer(), 0)),
        namedtype.NamedType("parameters", implicit(univ.BitString(), 1)),
        namedtype.NamedType("services", implicit(univ.BitString(), 2)),
    )


class InitiateResponse(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(9, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("pdu", implicit(univ.Integer(), 0)),
        namedtype.NamedType("calling", implicit(univ.Integer(), 1)),
        namedtype.NamedType("called", implicit(univ.Integer(), 2)),
        namedtype.NamedType("nesting", implicit(univ.Integer(), 3)),
        namedtype.NamedType("detail", implicit(InitiateDetail(), 4)),
    )


class Invoke(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("invoke", univ.Integer()),
        namedtype.NamedType("service", univ.Any()),
    )


class VariableRequest(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(6, True))
    componentType = namedtype.NamedTypes(namedtype.NamedType("name", explicit(ObjectName(), 0)))


class VariableAttributes(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(6, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("deletable", implicit(univ.Boolean(), 0)),
        namedtype.NamedType("specification", explicit(univ.Any(), 2)),
    )


class NamedAttributes(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(15, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("deletable", implicit(univ.Boolean(), 0)),
        namedtype.NamedType("specification", univ.Any()),
    )


class ArrayType(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(1, True))
    componentType = namedtype.NamedTypes(
        namedtype.DefaultedNamedType("packed", implicit(univ.Boolean(False), 0)),
        namedtype.NamedType("elements", implicit(univ.Integer(), 1)),
        namedtype.NamedType("element", explicit(univ.Any(), 2)),
    )


class ComponentType(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.OptionalNamedType("name", implicit(char.VisibleString(), 0)),
        namedtype.NamedType("specification", explicit(univ.Any(), 1)),
    )


class StructureType(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(2, True))
    componentType = namedtype.NamedTypes(
        namedtype.DefaultedNamedType("packed", implicit(univ.Boolean(False), 0)),
        namedtype.NamedType("components", implicit(univ.SequenceOf(componentType=ComponentType()), 1)),
    )


class VariableSpecification(univ.Choice):
    componentType = namedtype.NamedTypes(namedtype.NamedType("name", explicit(ObjectName(), 0)))


class VariableDefinition(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("variable", VariableSpecification()),
        namedtype.OptionalNamedType("alternate", implicit(univ.SequenceOf(componentType=univ.Any()), 5)),
    )


class VariableAccess(univ.Choice):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("variables", implicit(univ.SequenceOf(componentType=VariableDefinition()), 0)),
        namedtype.NamedType("list", explicit(ObjectName(), 1)),
    )


class ReadRequest(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(4, True))
    componentType = namedtype.NamedTypes(
        namedtype.DefaultedNamedType("withResult", implicit(univ.Boolean(False), 0)),
        namedtype.NamedType("access", explicit(VariableAccess(), 1)),
    )


class ReadResponse(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(4, True))
    componentType = namedtype.NamedTypes(
        namedtype.OptionalNamedType("access", explicit(univ.Any(), 0)),
        namedtype.NamedType("results", implicit(univ.SequenceOf(componentType=univ.Any()), 1)),
    )


class ListAttributes(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(12, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("deletable", implicit(univ.Boolean(), 0)),
        namedtype.NamedType("variables", implicit(univ.SequenceOf(componentType=VariableDefinition()), 1)),
    )


class IndexSelection(univ.Choice):
    componentType = namedtype.NamedTypes(namedtype.NamedType("index", implicit(univ.Integer(), 1)))


class NestedAccess(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(0, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("selection", IndexSelection()),
        namedtype.NamedType("nested", univ.SequenceOf(componentType=univ.Any())),
    )


def identity(name):
    """Extract the exact known fixture owner; VMD/association names remain different."""
    if name.getName() == "domain":
        return str(name["domain"]["domain"]), str(name["domain"]["item"])
    return name.getName(), str(name.getComponent())


def nested_type(item, wire):
    """Add one explicit outer dimension around the actual publisher's array type."""
    def outer(element):
        value = ArrayType()
        value["elements"] = 2
        value["element"] = element
        return encoder.encode(value)
    if item == "GGIO1$MX$Vector$mag":
        decode(wire, ArrayType())
        return outer(wire)
    if item == "GGIO1$MX$Vector":
        value = decode(wire, StructureType())
        found = 0
        for component in value["components"]:
            if str(component["name"]) == "mag":
                original = component["specification"].asOctets()
                decode(original, ArrayType())
                component["specification"] = outer(original)
                found += 1
        if found != 1:
            raise ValueError("nested fixture requires exactly one mag field")
        return encoder.encode(value)
    return wire


def nested_value(item, wire):
    """Represent two real rows, each preserving the original inner array octets."""
    def outer(element):
        decode(element, implicit(univ.SequenceOf(componentType=univ.Any()), 1))
        value = implicit(univ.SequenceOf(componentType=univ.Any()), 1)
        value[0], value[1] = element, element
        return encoder.encode(value)
    if item == "GGIO1$MX$Vector$mag":
        return outer(wire)
    if item == "GGIO1$MX$Vector":
        value = decode(wire, implicit(univ.SequenceOf(componentType=univ.Any()), 2))
        if len(value) != 1:
            raise ValueError("nested value fixture requires one mag field")
        value[0] = outer(value[0].asOctets())
        return encoder.encode(value)
    return wire


def nested_members(wire):
    """Preserve ordered duplicate slots while inserting the second concrete index."""
    value = decode(wire, ListAttributes())
    changed = 0
    for member in value["variables"]:
        domain, item = identity(member["variable"]["name"])
        if (domain, item) == ("PlantDomain", "GGIO1$MX$Vector$mag"):
            alternate = member["alternate"]
            if len(alternate) != 1:
                raise ValueError("nested fixture requires one original access path")
            first = decode(alternate[0].asOctets(), NestedAccess())
            index = int(first["selection"]["index"])
            if index not in (0, 1):
                raise ValueError("nested fixture supports only the two reviewed report slots")
            second = NestedAccess()
            second["selection"]["index"] = index
            second["nested"] = decode(encoder.encode(first["nested"]), univ.SequenceOf(componentType=univ.Any()))
            first["nested"].clear()
            first["nested"][0] = encoder.encode(second)
            alternate[0] = encoder.encode(first)
            changed += 1
    if changed != 2:
        raise ValueError("nested fixture requires both original array member slots")
    return encoder.encode(value)


class ExternalChoice(univ.Choice):
    componentType = namedtype.NamedTypes(namedtype.NamedType("single", explicit(univ.Any(), 0)))


class External(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(tag.Tag(tag.tagClassUniversal, tag.tagFormatConstructed, 8))
    componentType = namedtype.NamedTypes(
        namedtype.OptionalNamedType("direct", univ.ObjectIdentifier()),
        namedtype.OptionalNamedType("indirect", univ.Integer()),
        namedtype.NamedType("encoding", ExternalChoice()),
    )


class Aare(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(tag.Tag(tag.tagClassApplication, tag.tagFormatConstructed, 1))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("application", explicit(univ.ObjectIdentifier(), 1)),
        namedtype.NamedType("result", explicit(univ.Integer(), 2)),
        namedtype.NamedType("diagnostic", explicit(univ.Any(), 3)),
        namedtype.NamedType("information", implicit(univ.SequenceOf(componentType=External()), 30)),
    )


class Pdv(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.OptionalNamedType("transfer", univ.ObjectIdentifier()),
        namedtype.NamedType("identifier", univ.Integer()),
        namedtype.NamedType("value", ExternalChoice()),
    )


class Full(univ.SequenceOf):
    componentType = Pdv()
    tagSet = univ.SequenceOf.tagSet.tagImplicitly(tag.Tag(tag.tagClassApplication, tag.tagFormatConstructed, 1))


class CpaNormal(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.OptionalNamedType("selector", implicit(univ.OctetString(), 3)),
        namedtype.NamedType("results", implicit(univ.SequenceOf(componentType=univ.Any()), 5)),
        namedtype.NamedType("data", Full()),
    )


class Mode(univ.Set):
    componentType = namedtype.NamedTypes(namedtype.NamedType("value", implicit(univ.Integer(), 0)))


class Cpa(univ.Set):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("mode", implicit(Mode(), 0)),
        namedtype.NamedType("normal", implicit(CpaNormal(), 2)),
    )


def decode(wire, schema):
    """Require one exact independent schema value without trailing octets."""
    value, trailing = decoder.decode(wire, asn1Spec=schema)
    if trailing:
        raise ValueError("trailing independent ASN.1 input")
    return value


def session_length(data, offset):
    """Parse the ISO session LI, including its explicit extended form."""
    if offset >= len(data):
        raise ValueError("short session length")
    value = data[offset]
    if value != 255:
        return value, offset + 1
    if offset + 3 > len(data):
        raise ValueError("short extended session length")
    return int.from_bytes(data[offset + 1:offset + 3], "big"), offset + 3


def length(value):
    """Encode bounded session length; the BER engine owns all ASN.1 lengths."""
    if not 0 <= value <= 65535:
        raise ValueError("session capacity exceeded")
    return bytes([value]) if value < 255 else b"\xff" + value.to_bytes(2, "big")


def advertise(payload):
    """Only this independent alias peer advertises its implemented service 15."""
    count, start = session_length(payload, 1)
    if start + count != len(payload):
        raise ValueError("test peer requires a complete Session AC")
    fields = []
    while start < len(payload):
        number = payload[start]
        count, begin = session_length(payload, start + 1)
        end = begin + count
        if end > len(payload):
            raise ValueError("Session AC parameter exceeds input")
        value = payload[begin:end]
        if number == 0xc1:
            cpa = decode(value, Cpa())
            aare = decode(cpa["normal"]["data"][0]["value"]["single"].asOctets(), Aare())
            initiate = decode(aare["information"][0]["encoding"]["single"].asOctets(), InitiateResponse())
            services = list(initiate["detail"]["services"])
            services[15] = 1
            initiate["detail"]["services"] = tuple(services)
            aare["information"][0]["encoding"]["single"] = encoder.encode(initiate)
            cpa["normal"]["data"][0]["value"]["single"] = encoder.encode(aare)
            value = encoder.encode(cpa)
        fields.append(bytes([number]) + length(len(value)) + value)
        start = end
    value = b"".join(fields)
    return b"\x0e" + length(len(value)) + value


def scoped(scope, item):
    """Construct the same item in three distinct MMS scopes."""
    name = ObjectName()
    if scope == "domain":
        name[scope]["domain"] = "PlantDomain"
        name[scope]["item"] = item
    else:
        name[scope] = item
    return name


def alias(name):
    """Produce an independently encoded TypeSpecification named alternative."""
    specification = TypeSpecification()
    specification["named"].setComponentByName(name.getName(), name.getComponent())
    return encoder.encode(specification)


def receive(stream):
    """Bound framing and reads; EOF at a packet boundary ends the association."""
    def exact(count, boundary=False):
        result = bytearray()
        while len(result) < count:
            chunk = stream.recv(count - len(result))
            if not chunk:
                if boundary and not result:
                    return None
                raise EOFError("truncated test TPKT")
            result.extend(chunk)
        return bytes(result)
    header = exact(4, True)
    if header is None:
        return None
    count = int.from_bytes(header[2:], "big")
    if header[:2] != b"\x03\x00" or not 7 <= count <= 65535:
        raise ValueError("invalid test TPKT")
    return header + exact(count - 4)


def frame(payload):
    """Carry one complete COTP DT in bounded TPKT framing."""
    count = len(payload) + 7
    if count > 65535:
        raise ValueError("test response too large")
    return b"\x03\x00" + count.to_bytes(2, "big") + b"\x02\xf0\x80" + payload


def association(client, upstream, stopped, nested_arrays):
    """One bounded owner handles both sockets and scoped definitions until EOF."""
    definitions, variables, pending, queries, reads = {}, {}, {}, [], {}
    with selectors.DefaultSelector() as selected:
        selected.register(client, selectors.EVENT_READ)
        selected.register(upstream, selectors.EVENT_READ)
        while not stopped.is_set():
            for ready, _ in selected.select(0.1):
                source = ready.fileobj
                destination = upstream if source is client else client
                packet = receive(source)
                if packet is None:
                    print(json.dumps({"alias_peer": "association_closed", "variables": len(variables), "named_queries": queries}), flush=True)
                    return
                if packet[4:7] != b"\x02\xf0\x80":
                    destination.sendall(packet)
                    continue
                payload = packet[7:]
                if source is upstream and payload[0] == 0x0e:
                    client.sendall(frame(advertise(payload)))
                    continue
                if not payload.startswith(b"\x01\x00\x01\x00"):
                    destination.sendall(packet)
                    continue
                full = decode(payload[4:], Full())
                if len(full) != 1 or int(full[0]["identifier"]) != 3:
                    raise ValueError("test peer expected one MMS PDV")
                wire = full[0]["value"]["single"].asOctets()
                if wire[0] not in (0xa0, 0xa1):
                    destination.sendall(packet)
                    continue
                pdu = decode(wire, implicit(Invoke(), wire[0] - 0xa0))
                invoke = int(pdu["invoke"])
                service = pdu["service"].asOctets()
                if source is client and service[0] == 0xa6:
                    if len(pending) >= 128:
                        raise ValueError("test pending request bound exceeded")
                    pending[invoke] = encoder.encode(decode(service, VariableRequest())["name"])
                elif nested_arrays and source is client and service[0] == 0xa4:
                    request = decode(service, ReadRequest())
                    if request["access"].getName() == "variables":
                        if len(reads) >= 128:
                            raise ValueError("nested read admission bound exceeded")
                        reads[invoke] = [identity(variable["variable"]["name"]) for variable in request["access"]["variables"]]
                elif source is client and service[0] == 0xaf:
                    request = decode(wire, Request())
                    name = request["name"]
                    key = encoder.encode(ObjectName().setComponentByName(name.getName(), name.getComponent()))
                    if key not in definitions:
                        raise ValueError("undefined test named type")
                    queries.append({"scope": name.getName(), "item": str(name.getComponent()), "invoke": invoke})
                    if len(queries) > 1024:
                        raise ValueError("test query work bound exceeded")
                    attributes = NamedAttributes()
                    attributes["deletable"] = False
                    attributes["specification"] = definitions[key]
                    response = implicit(Invoke(), 1)
                    response["invoke"] = invoke
                    response["service"] = encoder.encode(attributes)
                    full[0]["value"]["single"] = encoder.encode(response)
                    client.sendall(frame(b"\x01\x00\x01\x00" + encoder.encode(full)))
                    continue
                elif source is upstream and service[0] == 0xa6 and invoke in pending:
                    variable = pending.pop(invoke)
                    attributes = decode(service, VariableAttributes())
                    actual = attributes["specification"].asOctets()
                    if nested_arrays:
                        domain, item = identity(decode(variable, explicit(ObjectName(), 0)))
                        if domain == "PlantDomain":
                            actual = nested_type(item, actual)
                    if variable not in variables:
                        if len(variables) >= 128:
                            raise ValueError("test named catalog bound exceeded")
                        variables[variable] = f"Native{len(variables) + 1}"
                    names = [scoped(scope, variables[variable]) for scope in ("vmd", "domain", "association")]
                    for name, body in zip(names, (alias(names[1]), alias(names[2]), actual)):
                        definitions[encoder.encode(name)] = body
                    attributes["specification"] = alias(names[0])
                    pdu["service"] = encoder.encode(attributes)
                    full[0]["value"]["single"] = encoder.encode(pdu)
                    destination.sendall(frame(b"\x01\x00\x01\x00" + encoder.encode(full)))
                    continue
                elif nested_arrays and source is upstream and service[0] == 0xac:
                    pdu["service"] = nested_members(service)
                    full[0]["value"]["single"] = encoder.encode(pdu)
                    destination.sendall(frame(b"\x01\x00\x01\x00" + encoder.encode(full)))
                    continue
                elif nested_arrays and source is upstream and service[0] == 0xa4 and invoke in reads:
                    references = reads.pop(invoke)
                    response = decode(service, ReadResponse())
                    if len(references) != len(response["results"]):
                        raise ValueError("nested read result count mismatch")
                    for index, (domain, item) in enumerate(references):
                        if domain == "PlantDomain":
                            actual = response["results"][index].asOctets()
                            if actual[0] != 0x80:
                                response["results"][index] = nested_value(item, actual)
                    pdu["service"] = encoder.encode(response)
                    full[0]["value"]["single"] = encoder.encode(pdu)
                    destination.sendall(frame(b"\x01\x00\x01\x00" + encoder.encode(full)))
                    continue
                destination.sendall(packet)


def main():
    """Own the fixed publisher, bounded workers and sockets through signal shutdown."""
    if not sys.flags.isolated or not sys.dont_write_bytecode or sys.prefix == sys.base_prefix:
        raise RuntimeError("Alias test peer requires an isolated -I -B virtual environment")
    if pyasn1.__version__ != "0.6.5":
        raise RuntimeError("Alias test peer requires pyasn1 0.6.5")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--peer-bin", required=True)
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--edition", choices=("ed1", "ed2", "ed21"), default="ed21")
    parser.add_argument("--no-data-reference", action="store_true")
    parser.add_argument("--nested-arrays", action="store_true", help="serve the reviewed 2x3 type/value and two-index member fixture")
    args = parser.parse_args()
    print("NG_REFERENCE", json.dumps({
        "entry": sys.executable, "prefix": sys.prefix, "version": sys.version.split()[0],
        "cacheTag": sys.implementation.cache_tag, "isolated": bool(sys.flags.isolated),
        "noBytecode": sys.dont_write_bytecode, "library": pyasn1.__version__,
        "modules": [pyasn1.__file__, decoder.__file__, encoder.__file__],
    }), file=sys.stderr, flush=True)
    stopped, slots, lock = threading.Event(), threading.BoundedSemaphore(8), threading.Lock()
    active, failures, futures = set(), [], []
    with socket.socket() as port:
        port.bind(("127.0.0.1", 0))
        upstream_port = port.getsockname()[1]
    command = [args.peer_bin, args.edition, str(upstream_port)]
    if args.no_data_reference:
        command.append("no-data-reference")
    peer = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=None, text=True)
    listener = socket.socket()
    def stop(_signal, _frame):
        stopped.set()
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    try:
        with selectors.DefaultSelector() as ready:
            ready.register(peer.stdout, selectors.EVENT_READ)
            if not ready.select(5) or peer.stdout.readline().strip() != "READY":
                raise RuntimeError("pinned publisher failed to become ready")
        listener.bind(("127.0.0.1", args.port))
        listener.listen(8)
        listener.settimeout(0.1)
        print("READY", flush=True)
        with ThreadPoolExecutor(max_workers=8) as owners:
            def own(client):
                upstream = None
                try:
                    upstream = socket.create_connection(("127.0.0.1", upstream_port), 5)
                    client.settimeout(5)
                    with lock:
                        active.update((client, upstream))
                    association(client, upstream, stopped, args.nested_arrays)
                except (OSError, EOFError) as error:
                    if not stopped.is_set():
                        failures.append(repr(error))
                except Exception as error:
                    failures.append(repr(error))
                    print(json.dumps({"alias_peer_error": repr(error)}), flush=True)
                    stopped.set()
                finally:
                    with lock:
                        for stream in (client, upstream):
                            if stream is not None:
                                active.discard(stream)
                                stream.close()
                    slots.release()
            while not stopped.is_set():
                if peer.poll() is not None:
                    raise RuntimeError("pinned publisher exited while proxy was active")
                try:
                    client, _ = listener.accept()
                except socket.timeout:
                    continue
                if not slots.acquire(blocking=False):
                    client.close()
                    continue
                futures.append(owners.submit(own, client))
                futures[:] = [future for future in futures if not future.done()]
            with lock:
                for stream in active:
                    stream.shutdown(socket.SHUT_RDWR)
        for future in futures:
            future.result()
    finally:
        listener.close()
        peer.terminate()
        try:
            peer.wait(timeout=5)
        except subprocess.TimeoutExpired:
            peer.kill()
            peer.wait()
            raise RuntimeError("pinned publisher failed owned shutdown")
    if failures or peer.returncode:
        raise RuntimeError(f"alias peer failed: {failures}; publisher exit {peer.returncode}")


if __name__ == "__main__":
    main()
