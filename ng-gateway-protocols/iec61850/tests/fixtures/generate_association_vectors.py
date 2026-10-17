"""Independent BER engine vectors; run with pyasn1==0.6.1.

Schema is transcribed for these bounded examples from ITU-T X.226 (07/1994)
section 8.2 and X.227 (04/1995) section 9.1. No IEC 61850 stack source is used.
These are independent codec vectors, not industrial IED interoperability proof.
"""
from pathlib import Path
from pyasn1.codec.ber.encoder import encode
from pyasn1.type import namedtype, tag, univ


def implicit(value, number, cls=tag.tagClassContext):
    return value.subtype(implicitTag=tag.Tag(cls, value.tagSet[-1].tagFormat, number))


def explicit(value, number):
    return value.subtype(explicitTag=tag.Tag(tag.tagClassContext, tag.tagFormatConstructed, number))


class ExternalChoice(univ.Choice):
    componentType = namedtype.NamedTypes(namedtype.NamedType('single', explicit(univ.Any(), 0)), namedtype.NamedType('octets', implicit(univ.OctetString(), 1)), namedtype.NamedType('bits', implicit(univ.BitString(), 2)))


class External(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(tag.Tag(tag.tagClassUniversal, tag.tagFormatConstructed, 8))
    componentType = namedtype.NamedTypes(namedtype.OptionalNamedType('direct', univ.ObjectIdentifier()), namedtype.OptionalNamedType('indirect', univ.Integer()), namedtype.NamedType('encoding', ExternalChoice()))


class Aarq(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(tag.Tag(tag.tagClassApplication, tag.tagFormatConstructed, 0))
    componentType = namedtype.NamedTypes(namedtype.NamedType('application', explicit(univ.ObjectIdentifier(), 1)), namedtype.OptionalNamedType('information', implicit(univ.SequenceOf(componentType=External()), 30)))


class Diagnostic(univ.Choice):
    componentType = namedtype.NamedTypes(namedtype.NamedType('user', explicit(univ.Integer(), 1)), namedtype.NamedType('provider', explicit(univ.Integer(), 2)))


class Aare(univ.Sequence):
    tagSet = univ.Sequence.tagSet.tagImplicitly(tag.Tag(tag.tagClassApplication, tag.tagFormatConstructed, 1))
    componentType = namedtype.NamedTypes(namedtype.NamedType('application', explicit(univ.ObjectIdentifier(), 1)), namedtype.NamedType('result', explicit(univ.Integer(), 2)), namedtype.NamedType('diagnostic', explicit(Diagnostic(), 3)))


class Context(univ.Sequence):
    componentType = namedtype.NamedTypes(namedtype.NamedType('identifier', univ.Integer()), namedtype.NamedType('abstract', univ.ObjectIdentifier()), namedtype.NamedType('transfers', univ.SequenceOf(componentType=univ.ObjectIdentifier())))


class ContextResult(univ.Sequence):
    componentType = namedtype.NamedTypes(namedtype.NamedType('result', implicit(univ.Integer(), 0)), namedtype.OptionalNamedType('transfer', implicit(univ.ObjectIdentifier(), 1)), namedtype.OptionalNamedType('reason', implicit(univ.Integer(), 2)))


class Mode(univ.Set):
    componentType = namedtype.NamedTypes(namedtype.NamedType('value', implicit(univ.Integer(), 0)))


class Pdv(univ.Sequence):
    componentType = namedtype.NamedTypes(namedtype.OptionalNamedType('transfer', univ.ObjectIdentifier()), namedtype.NamedType('identifier', univ.Integer()), namedtype.NamedType('value', ExternalChoice()))


class Full(univ.SequenceOf):
    componentType = Pdv()
    tagSet = univ.SequenceOf.tagSet.tagImplicitly(tag.Tag(tag.tagClassApplication, tag.tagFormatConstructed, 1))


class CpNormal(univ.Sequence):
    componentType = namedtype.NamedTypes(namedtype.OptionalNamedType('contexts', implicit(univ.SequenceOf(componentType=Context()), 4)), namedtype.OptionalNamedType('data', Full()))


class Cp(univ.Set):
    componentType = namedtype.NamedTypes(namedtype.NamedType('mode', implicit(Mode(), 0)), namedtype.NamedType('normal', implicit(CpNormal(), 2)))


class CpaNormal(univ.Sequence):
    componentType = namedtype.NamedTypes(namedtype.OptionalNamedType('results', implicit(univ.SequenceOf(componentType=ContextResult()), 5)), namedtype.OptionalNamedType('data', Full()))


class Cpa(univ.Set):
    componentType = namedtype.NamedTypes(namedtype.NamedType('mode', implicit(Mode(), 0)), namedtype.NamedType('normal', implicit(CpaNormal(), 2)))


vectors = {}
request = Aarq(); request['application'] = '1.2.3'
vectors['aarq'] = encode(request)
request['information'][0]['indirect'] = 3
request['information'][0]['encoding']['single'] = encode(univ.Integer(42))
vectors['aarq_external'] = encode(request)
# pyasn1 0.6.1 emits an EOC after the definite explicit OID wrapper.
# Its own decoder returns trailing data; preserve this as a negative vector.
vectors['pyasn1_061_invalid_aarq_indefinite'] = encode(request, defMode=False)
vectors['aarq_outer_indefinite'] = bytes([0x60, 0x80]) + vectors['aarq_external'][2:] + bytes([0, 0])
response = Aare(); response['application'] = '1.2.3'; response['result'] = 0; response['diagnostic']['user'] = 0
vectors['aare'] = encode(response)
response['result'] = 1; response['diagnostic']['provider'] = 2
vectors['aare_rejected'] = encode(response)
for name, application_id, reason in [('rlrq', 2, 0), ('rlre', 3, 1), ('abrt', 4, 1)]:
    value = implicit(univ.Sequence(componentType=namedtype.NamedTypes(namedtype.NamedType('reason', implicit(univ.Integer(), 0)))), application_id, tag.tagClassApplication)
    value['reason'] = reason; vectors[name] = encode(value)
request = Aarq(); request['application'] = '1.2.3'
cp = Cp(); cp['mode']['value'] = 1
for index, (identifier, syntax) in enumerate([(1, '2.2.1.0.1'), (3, '1.2.3')]):
    cp['normal']['contexts'][index]['identifier'] = identifier
    cp['normal']['contexts'][index]['abstract'] = syntax
    cp['normal']['contexts'][index]['transfers'][0] = '2.1.1'
cp['normal']['data'][0]['identifier'] = 1
cp['normal']['data'][0]['value']['single'] = encode(request)
vectors['cp'] = encode(cp); vectors['cp_indefinite'] = encode(cp, defMode=False)
cpa = Cpa(); cpa['mode']['value'] = 1
for index in (0, 1):
    cpa['normal']['results'][index]['result'] = 0
    cpa['normal']['results'][index]['transfer'] = '2.1.1'
cpa['normal']['data'][0]['identifier'] = 1
cpa['normal']['data'][0]['value']['single'] = vectors['aare']
vectors['cpa'] = encode(cpa)
reject = univ.Sequence(componentType=namedtype.NamedTypes(namedtype.NamedType('reason', implicit(univ.Integer(), 10))))
reject['reason'] = 2; vectors['cpr_provider'] = encode(reject)
full = Full(); full[0]['identifier'] = 3; full[0]['value']['single'] = encode(univ.Integer(42))
vectors['fully_encoded'] = encode(full)
Path(__file__).with_name('association_vectors.txt').write_text('# Generated with independent pyasn1 0.6.1; schema/version in adjacent script.\n' + ''.join(f'{name}={value.hex()}\n' for name, value in vectors.items()))
