#!/usr/bin/env python3
"""Generate scoped MMS named-type vectors using the independent pyasn1 BER codec.

Requires pyasn1 0.6.4 in an external test environment. Public wire syntax was
cross-checked with Wireshark's SISCO-derived MMS ASN.1, commit
7caf6e0b965c594e497c451d25273393f1869318. This is wire evidence, not IED conformance.
"""

from pathlib import Path

import pyasn1
from pyasn1.codec.ber import decoder, encoder
from pyasn1.type import char, namedtype, tag, univ


def context(number, constructed=False):
    """Create a context tag without implementing a BER encoder."""
    return tag.Tag(tag.tagClassContext, tag.tagFormatConstructed if constructed else tag.tagFormatSimple, number)


class DomainName(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("domain", char.VisibleString()),
        namedtype.NamedType("item", char.VisibleString()),
    )


class ObjectName(univ.Choice):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("vmd", char.VisibleString().subtype(implicitTag=context(0))),
        namedtype.NamedType("domain", DomainName().subtype(implicitTag=context(1, True))),
        namedtype.NamedType("association", char.VisibleString().subtype(implicitTag=context(2))),
    )


class TypeSpecification(univ.Choice):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("named", ObjectName().subtype(explicitTag=context(0, True))),
        namedtype.NamedType("unsigned", univ.Integer().subtype(implicitTag=context(6))),
        namedtype.NamedType("boolean", univ.Null().subtype(implicitTag=context(3))),
    )


class Attributes(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("deletable", univ.Boolean().subtype(implicitTag=context(0))),
        namedtype.NamedType("specification", TypeSpecification()),
    )


class Request(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(0, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("invoke", univ.Integer()),
        namedtype.NamedType("name", ObjectName().subtype(implicitTag=context(15, True))),
    )


class Response(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(1, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("invoke", univ.Integer()),
        namedtype.NamedType("attributes", Attributes().subtype(implicitTag=context(15, True))),
    )


class InitiateDetail(univ.Sequence):
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("version", univ.Integer().subtype(implicitTag=context(0))),
        namedtype.NamedType("parameters", univ.BitString().subtype(implicitTag=context(1))),
        namedtype.NamedType("services", univ.BitString().subtype(implicitTag=context(2))),
    )


class InitiateResponse(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(context(9, True))
    componentType = namedtype.NamedTypes(
        namedtype.NamedType("pdu", univ.Integer().subtype(implicitTag=context(0))),
        namedtype.NamedType("calling", univ.Integer().subtype(implicitTag=context(1))),
        namedtype.NamedType("called", univ.Integer().subtype(implicitTag=context(2))),
        namedtype.NamedType("nesting", univ.Integer().subtype(implicitTag=context(3))),
        namedtype.NamedType("detail", InitiateDetail().subtype(implicitTag=context(4, True))),
    )


def scoped_name(name, scope):
    """Populate exact name scope; equal item strings do not merge identities."""
    if scope == "domain":
        name[scope]["domain"] = "PlantDomain"
        name[scope]["item"] = "UInt32"
    else:
        name[scope] = "UInt32"


def encoded(value):
    """Require independent schema decoding to consume the entire generated PDU."""
    wire = encoder.encode(value)
    decoded, trailing = decoder.decode(wire, asn1Spec=type(value)())
    if trailing or encoder.encode(decoded) != wire:
        raise ValueError("Independent named-type vector did not verify")
    return wire.hex()


if __name__ == "__main__":
    if pyasn1.__version__ != "0.6.4":
        raise RuntimeError("Named-type vectors require pinned pyasn1 0.6.4")
    vectors = ["# Independent pyasn1 0.6.4 BER; MMS service 15, all ObjectName scopes."]
    for scope in ("vmd", "domain", "association"):
        request = Request()
        request["invoke"] = 7
        scoped_name(request["name"], scope)
        vectors.append(f"request_{scope}={encoded(request)}")
        response = Response()
        response["invoke"] = 7
        response["attributes"]["deletable"] = False
        scoped_name(response["attributes"]["specification"]["named"], scope)
        vectors.append(f"response_{scope}={encoded(response)}")
    response = Response()
    response["invoke"] = 7
    response["attributes"]["deletable"] = True
    response["attributes"]["specification"]["unsigned"] = 32
    vectors.append(f"response_unsigned={encoded(response)}")
    # Real native association: VMD -> domain -> association -> concrete unsigned.
    for invoke, scope, dependency in ((1, "vmd", "domain"), (2, "domain", "association"), (3, "association", None)):
        request = Request()
        request["invoke"] = invoke
        scoped_name(request["name"], scope)
        vectors.append(f"native_request_{scope}={encoded(request)}")
        response = Response()
        response["invoke"] = invoke
        response["attributes"]["deletable"] = False
        if dependency:
            scoped_name(response["attributes"]["specification"]["named"], dependency)
        else:
            response["attributes"]["specification"]["unsigned"] = 32
        vectors.append(f"native_response_{scope}={encoded(response)}")
    response = Response()
    response["invoke"] = 1
    response["attributes"]["deletable"] = False
    scoped_name(response["attributes"]["specification"]["named"], "vmd")
    vectors.append(f"native_response_self_cycle={encoded(response)}")
    for supported in (True, False):
        response = InitiateResponse()
        response["pdu"] = 65000
        response["calling"] = 1
        response["called"] = 0
        response["nesting"] = 10
        response["detail"]["version"] = 1
        response["detail"]["parameters"] = tuple(int(i in (0, 1, 2, 3)) for i in range(11))
        response["detail"]["services"] = tuple(int(i in ((1, 4, 6, 15) if supported else (1, 4, 6))) for i in range(85))
        vectors.append(f"native_initiate_{'supported' if supported else 'unsupported'}={encoded(response)}")
    Path(__file__).with_name("mms_named_type_vectors.txt").write_text("\n".join(vectors) + "\n")
