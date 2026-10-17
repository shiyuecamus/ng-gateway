//! Normal-mode ACSE APDUs from X.227 (04/1995) §9.1, with §7.4 extensibility.
//! All wire fields use their declared explicit/implicit tags. No MMS object or
//! application-context identifier is hard-coded into this generic OSI layer.

use crate::{
    asn1::{
        application, bit_string, children, context, encode_embedded, explicit, oid, ordered,
        string_octets, universal, DecodeBudget, EmbeddedValue, ObjectIdentifier,
    },
    ber::{Class, Element, EncodeLimits, LengthForm, Writer},
    error::ProtocolError,
};
use bytes::Bytes;
use std::borrow::Cow;

/// Per-value local limits, in addition to the caller's cumulative decode budget.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_external_values: usize,
    pub max_negotiation_bit_bytes: usize,
    pub max_oid_bytes: usize,
    pub max_information_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_external_values: 16,
            max_negotiation_bit_bytes: 32,
            max_oid_bytes: 128,
            max_information_bytes: 1024 * 1024,
        }
    }
}
/// X.227 form-2 application-entity naming components. Invocation identifiers are
/// locally limited to i64, with an explicit error rather than truncation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntityName<'a> {
    pub application_title: Option<ObjectIdentifier<'a>>,
    pub entity_qualifier: Option<i64>,
    pub application_invocation: Option<i64>,
    pub entity_invocation: Option<i64>,
}
/// An EXTERNAL retains its actual syntax/context references; application code
/// must validate them against the negotiated presentation contexts.
#[derive(Debug, PartialEq, Eq)]
pub struct External<'a> {
    pub direct_reference: Option<ObjectIdentifier<'a>>,
    pub indirect_reference: Option<i128>,
    pub descriptor: Option<Cow<'a, [u8]>>,
    pub encoding: EmbeddedValue<'a>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct AssociateRequest<'a> {
    /// Whether the peer offers kernel protocol version 1. Unknown offered bits
    /// are ignored only in AARQ; an offer without v1 cannot be accepted.
    pub version_one: bool,
    pub application_context: ObjectIdentifier<'a>,
    pub called: EntityName<'a>,
    pub calling: EntityName<'a>,
    pub implementation_information: Option<Cow<'a, [u8]>>,
    pub information: Vec<External<'a>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssociateResult {
    Accepted,
    RejectedPermanent,
    RejectedTransient,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Diagnostic {
    User(u8),
    Provider(u8),
}
#[derive(Debug, PartialEq, Eq)]
pub struct AssociateResponse<'a> {
    pub application_context: ObjectIdentifier<'a>,
    pub result: AssociateResult,
    pub diagnostic: Diagnostic,
    pub responding: EntityName<'a>,
    pub implementation_information: Option<Cow<'a, [u8]>>,
    pub information: Vec<External<'a>>,
}
/// Release response reason 1 means `not-finished`; it is not itself the release
/// result. Affirmative/negative is supplied by the Presentation service.
#[derive(Debug, PartialEq, Eq)]
pub struct Release<'a> {
    pub reason: Option<u8>,
    pub information: Vec<External<'a>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortSource {
    User,
    Provider,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Abort<'a> {
    pub source: AbortSource,
    pub information: Vec<External<'a>>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Apdu<'a> {
    AssociateRequest(AssociateRequest<'a>),
    AssociateResponse(AssociateResponse<'a>),
    ReleaseRequest(Release<'a>),
    ReleaseResponse(Release<'a>),
    Abort(Abort<'a>),
}
fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "ACSE",
        reason,
    }
}
fn unsupported(feature: &'static str) -> ProtocolError {
    ProtocolError::UnsupportedAssociation {
        layer: "ACSE",
        feature,
    }
}
fn limit(count: usize, maximum: usize, resource: &'static str) -> Result<(), ProtocolError> {
    if count > maximum {
        Err(ProtocolError::LimitExceeded {
            resource,
            limit: maximum,
        })
    } else {
        Ok(())
    }
}
fn bounded_oid<'a>(
    el: &Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<ObjectIdentifier<'a>, ProtocolError> {
    limit(
        el.primitive()?.len(),
        limits.max_oid_bytes,
        "ACSE OID bytes",
    )?;
    oid(el, budget)
}
fn octets<'a>(
    el: &Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Cow<'a, [u8]>, ProtocolError> {
    string_octets(el, limits.max_information_bytes, budget)
}
fn explicit_integer(el: Element<'_>) -> Result<i128, ProtocolError> {
    let inner = explicit(el)?;
    if inner.tag != universal(2, false) {
        return Err(invalid("explicit INTEGER has wrong inner tag"));
    }
    inner.integer_i128()
}
fn name_field<'a>(
    name: &mut EntityName<'a>,
    index: u32,
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<(), ProtocolError> {
    if !el.tag.constructed {
        return Err(invalid("entity name component must be explicit"));
    }
    if index == 0 {
        let inner = explicit(el)?;
        if inner.tag != universal(6, false) {
            return Err(unsupported("AP-title form 1"));
        }
        name.application_title = Some(bounded_oid(&inner, limits, budget)?);
    } else {
        let value = i64::try_from(explicit_integer(el)?)
            .map_err(|_| unsupported("entity identifier outside i64"))?;
        match index {
            1 => name.entity_qualifier = Some(value),
            2 => name.application_invocation = Some(value),
            3 => name.entity_invocation = Some(value),
            _ => return Err(invalid("entity-name component index")),
        }
    }
    Ok(())
}
fn version(
    el: &Element<'_>,
    offer: bool,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<bool, ProtocolError> {
    if el.tag.class != Class::Context || el.tag.number != 0 {
        return Err(invalid("protocol-version tag"));
    }
    let owned = bit_string(el, limits.max_negotiation_bit_bytes, budget)?;
    let bits = owned.as_bits()?;
    budget.work(bits.len())?;
    if !offer && (1..bits.len()).any(|index| bits.bit(index) == Some(true)) {
        return Err(invalid("unknown negotiated ACSE version"));
    }
    Ok(bits.bit(0) == Some(true))
}
fn requirements(
    el: &Element<'_>,
    offer: bool,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<(), ProtocolError> {
    let owned = bit_string(el, limits.max_negotiation_bit_bytes, budget)?;
    let bits = owned.as_bits()?;
    budget.work(bits.len())?;
    if !(0..bits.len()).any(|index| bits.bit(index) == Some(true)) {
        return Err(invalid(
            "empty ACSE-requirements must be omitted for kernel",
        ));
    }
    if bits.bit(0) == Some(true) {
        return Err(unsupported("authentication functional unit"));
    }
    if bits.bit(1) == Some(true) {
        return Err(unsupported(
            "application-context negotiation functional unit",
        ));
    }
    if !offer && (2..bits.len()).any(|index| bits.bit(index) == Some(true)) {
        return Err(invalid("unknown negotiated ACSE functional unit"));
    }
    Ok(())
}
/// Decode exactly one APDU using a shared cumulative budget.
pub fn decode<'a>(
    bytes: &'a [u8],
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Apdu<'a>, ProtocolError> {
    let root = budget.parse(bytes)?;
    decode_element(root, limits, budget)
}
/// Consume an embedded, already BER-validated value without resetting or
/// double-charging its source slice. Schema work remains independently charged.
pub fn decode_element<'a>(
    root: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Apdu<'a>, ProtocolError> {
    if root.tag.class != Class::Application || !root.tag.constructed {
        return Err(invalid("APDU application tag"));
    }
    let kind = root.tag.number;
    if kind > 4 {
        return Err(unsupported("APDU kind"));
    }
    let fields = children(root, application(kind, true))?;
    budget.work(fields.len())?;
    match kind {
        0 => request(fields, limits, budget).map(Apdu::AssociateRequest),
        1 => response(fields, limits, budget).map(Apdu::AssociateResponse),
        2 | 3 => {
            let mut reason = None;
            let mut information = Vec::new();
            let mut previous = None;
            for el in fields {
                if el.tag.class != Class::Context {
                    return Err(invalid("release field class"));
                }
                ordered(&mut previous, el.tag.number)?;
                match el.tag.number {
                    0 if !el.tag.constructed => {
                        let value = el.unsigned_u64()?;
                        if !matches!(value, 0 | 1 | 30) {
                            return Err(invalid("release reason"));
                        }
                        reason = Some(value as u8);
                    }
                    30 => information = information_list(el, limits, budget)?,
                    _ => return Err(invalid("unknown release field")),
                }
            }
            let value = Release {
                reason,
                information,
            };
            Ok(if kind == 2 {
                Apdu::ReleaseRequest(value)
            } else {
                Apdu::ReleaseResponse(value)
            })
        }
        _ => {
            let mut source = None;
            let mut information = Vec::new();
            let mut previous = None;
            for el in fields {
                if el.tag.class != Class::Context {
                    return Err(invalid("abort field class"));
                }
                ordered(&mut previous, el.tag.number)?;
                match el.tag.number {
                    0 if !el.tag.constructed => {
                        source = Some(match el.unsigned_u64()? {
                            0 => AbortSource::User,
                            1 => AbortSource::Provider,
                            _ => return Err(invalid("abort source")),
                        })
                    }
                    1 => {
                        return Err(unsupported(
                            "abort diagnostic requires a non-kernel functional unit",
                        ))
                    }
                    30 => information = information_list(el, limits, budget)?,
                    _ => return Err(invalid("unknown abort field")),
                }
            }
            Ok(Apdu::Abort(Abort {
                source: source.ok_or(invalid("missing abort-source"))?,
                information,
            }))
        }
    }
}
fn request<'a>(
    fields: Vec<Element<'a>>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<AssociateRequest<'a>, ProtocolError> {
    let mut application_context = None;
    let mut version_one = true;
    let mut called = EntityName::default();
    let mut calling = EntityName::default();
    let mut implementation_information = None;
    let mut information = Vec::new();
    let mut previous = None;
    for el in fields {
        // X.227 §7.4 permits unknown tagged values only in incoming AARQ.
        if el.tag.class != Class::Context || !matches!(el.tag.number, 0..=13 | 29 | 30) {
            continue;
        }
        ordered(&mut previous, el.tag.number)?;
        match el.tag.number {
            0 => version_one = version(&el, true, limits, budget)?,
            1 => {
                let inner = explicit(el)?;
                if inner.tag != universal(6, false) {
                    return Err(invalid("application-context-name is not OID"));
                }
                application_context = Some(bounded_oid(&inner, limits, budget)?);
            }
            2..=5 => name_field(&mut called, el.tag.number - 2, el, limits, budget)?,
            6..=9 => name_field(&mut calling, el.tag.number - 6, el, limits, budget)?,
            10 => requirements(&el, true, limits, budget)?,
            11..=13 => return Err(unsupported("authentication or context-negotiation fields")),
            29 => implementation_information = Some(octets(&el, limits, budget)?),
            30 => information = information_list(el, limits, budget)?,
            _ => return Err(invalid("AARQ field construction")),
        }
    }
    Ok(AssociateRequest {
        version_one,
        application_context: application_context
            .ok_or(invalid("missing application-context-name"))?,
        called,
        calling,
        implementation_information,
        information,
    })
}
fn response<'a>(
    fields: Vec<Element<'a>>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<AssociateResponse<'a>, ProtocolError> {
    let mut application_context = None;
    let mut result = None;
    let mut diagnostic = None;
    let mut responding = EntityName::default();
    let mut implementation_information = None;
    let mut information = Vec::new();
    let mut previous = None;
    for el in fields {
        if el.tag.class != Class::Context {
            return Err(invalid("AARE field class"));
        }
        ordered(&mut previous, el.tag.number)?;
        match el.tag.number {
            0 => {
                if !version(&el, false, limits, budget)? {
                    return Err(unsupported("ACSE version other than 1"));
                }
            }
            1 => {
                let inner = explicit(el)?;
                if inner.tag != universal(6, false) {
                    return Err(invalid("application-context-name is not OID"));
                }
                application_context = Some(bounded_oid(&inner, limits, budget)?);
            }
            2 => {
                result = Some(match explicit_integer(el)? {
                    0 => AssociateResult::Accepted,
                    1 => AssociateResult::RejectedPermanent,
                    2 => AssociateResult::RejectedTransient,
                    _ => return Err(invalid("associate result")),
                })
            }
            3 => {
                let choice = explicit(el)?;
                let source = choice.tag;
                let number = explicit_integer(choice)?;
                diagnostic = Some(match (source, number) {
                    (tag, 0..=14) if tag == context(1, true) => Diagnostic::User(number as u8),
                    (tag, 0..=2) if tag == context(2, true) => Diagnostic::Provider(number as u8),
                    _ => return Err(invalid("associate source diagnostic")),
                });
            }
            4..=7 => name_field(&mut responding, el.tag.number - 4, el, limits, budget)?,
            8 => requirements(&el, false, limits, budget)?,
            9..=11 => return Err(unsupported("authentication or context-negotiation fields")),
            29 => implementation_information = Some(octets(&el, limits, budget)?),
            30 => information = information_list(el, limits, budget)?,
            _ => return Err(invalid("unknown AARE field")),
        }
    }
    Ok(AssociateResponse {
        application_context: application_context
            .ok_or(invalid("missing application-context-name"))?,
        result: result.ok_or(invalid("missing associate result"))?,
        diagnostic: diagnostic.ok_or(invalid("missing associate diagnostic"))?,
        responding,
        implementation_information,
        information,
    })
}
fn information_list<'a>(
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Vec<External<'a>>, ProtocolError> {
    let values = children(el, context(30, true))?;
    limit(
        values.len(),
        limits.max_external_values,
        "ACSE EXTERNAL values",
    )?;
    let mut result = budget.vector(values.len())?;
    for external in values {
        result.push(decode_external(external, limits, budget)?);
    }
    Ok(result)
}
/// Decode an EXTERNAL's optional references and mandatory encoding choice.
pub fn decode_external<'a>(
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<External<'a>, ProtocolError> {
    let fields = children(el, universal(8, true))?;
    budget.work(fields.len())?;
    let mut direct_reference = None;
    let mut indirect_reference = None;
    let mut descriptor = None;
    let mut encoding = None;
    let mut previous = None;
    for el in fields {
        let rank = match el.tag {
            tag if tag == universal(6, false) => 0,
            tag if tag == universal(2, false) => 1,
            tag if tag.class == Class::Universal && tag.number == 7 => 2,
            tag if tag.class == Class::Context && tag.number <= 2 => 3,
            _ => return Err(invalid("EXTERNAL field tag")),
        };
        ordered(&mut previous, rank)?;
        match rank {
            0 => direct_reference = Some(bounded_oid(&el, limits, budget)?),
            1 => indirect_reference = Some(el.integer_i128()?),
            2 => descriptor = Some(octets(&el, limits, budget)?),
            _ => {
                encoding = Some(match el.tag {
                    tag if tag == context(0, true) => {
                        limit(
                            el.encoded_len,
                            limits.max_information_bytes,
                            "ACSE embedded information bytes",
                        )?;
                        EmbeddedValue::SingleAsn1(explicit(el)?)
                    }
                    tag if tag.class == Class::Context && tag.number == 1 => {
                        EmbeddedValue::Octets(octets(&el, limits, budget)?)
                    }
                    tag if tag.class == Class::Context && tag.number == 2 => {
                        EmbeddedValue::Bits(bit_string(&el, limits.max_information_bytes, budget)?)
                    }
                    _ => return Err(invalid("EXTERNAL encoding construction")),
                })
            }
        }
    }
    Ok(External {
        direct_reference,
        indirect_reference,
        descriptor,
        encoding: encoding.ok_or(invalid("missing EXTERNAL encoding"))?,
    })
}
fn write_name(writer: &mut Writer, name: &EntityName<'_>, base: u32) -> Result<(), ProtocolError> {
    if let Some(title) = &name.application_title {
        writer.constructed(context(base, true), LengthForm::Definite, |w| {
            w.primitive(universal(6, false), title.contents())
        })?;
    }
    for (index, value) in [
        name.entity_qualifier,
        name.application_invocation,
        name.entity_invocation,
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(value) = value {
            writer.constructed(
                context(base + 1 + index as u32, true),
                LengthForm::Definite,
                |w| w.integer_i128(universal(2, false), i128::from(value)),
            )?;
        }
    }
    Ok(())
}
fn write_information(writer: &mut Writer, values: &[External<'_>]) -> Result<(), ProtocolError> {
    if values.is_empty() {
        return Ok(());
    }
    writer.constructed(context(30, true), LengthForm::Definite, |w| {
        for value in values {
            encode_external(w, value)?;
        }
        Ok(())
    })
}
/// Encode an EXTERNAL without bypassing the caller's BER writer quotas.
pub fn encode_external(writer: &mut Writer, value: &External<'_>) -> Result<(), ProtocolError> {
    writer.constructed(universal(8, true), LengthForm::Definite, |w| {
        if let Some(oid) = &value.direct_reference {
            w.primitive(universal(6, false), oid.contents())?;
        }
        if let Some(id) = value.indirect_reference {
            w.integer_i128(universal(2, false), id)?;
        }
        if let Some(bytes) = &value.descriptor {
            w.primitive(universal(7, false), bytes)?;
        }
        encode_embedded(w, &value.encoding)
    })
}
/// Encode through bounded BER, then validate the complete resulting schema with
/// the caller's shared validation budget. Invalid caller-built APDUs never escape.
pub fn encode(
    value: &Apdu<'_>,
    limits: Limits,
    encoding: EncodeLimits,
    validation: &mut DecodeBudget,
) -> Result<Bytes, ProtocolError> {
    let mut writer = Writer::new(encoding)?;
    match value {
        Apdu::AssociateRequest(request) => {
            writer.constructed(application(0, true), LengthForm::Definite, |w| {
                if !request.version_one {
                    return Err(unsupported("locally offered ACSE version other than 1"));
                }
                w.constructed(context(1, true), LengthForm::Definite, |w| {
                    w.primitive(universal(6, false), request.application_context.contents())
                })?;
                write_name(w, &request.called, 2)?;
                write_name(w, &request.calling, 6)?;
                if let Some(bytes) = &request.implementation_information {
                    w.primitive(context(29, false), bytes)?;
                }
                write_information(w, &request.information)
            })?
        }
        Apdu::AssociateResponse(response) => {
            writer.constructed(application(1, true), LengthForm::Definite, |w| {
                w.constructed(context(1, true), LengthForm::Definite, |w| {
                    w.primitive(universal(6, false), response.application_context.contents())
                })?;
                let result = match response.result {
                    AssociateResult::Accepted => 0,
                    AssociateResult::RejectedPermanent => 1,
                    AssociateResult::RejectedTransient => 2,
                };
                w.constructed(context(2, true), LengthForm::Definite, |w| {
                    w.integer_i128(universal(2, false), result)
                })?;
                let (source, diagnostic) = match response.diagnostic {
                    Diagnostic::User(value) => (1, value),
                    Diagnostic::Provider(value) => (2, value),
                };
                w.constructed(context(3, true), LengthForm::Definite, |w| {
                    w.constructed(context(source, true), LengthForm::Definite, |w| {
                        w.unsigned_u64(universal(2, false), u64::from(diagnostic))
                    })
                })?;
                write_name(w, &response.responding, 4)?;
                if let Some(bytes) = &response.implementation_information {
                    w.primitive(context(29, false), bytes)?;
                }
                write_information(w, &response.information)
            })?
        }
        Apdu::ReleaseRequest(release) | Apdu::ReleaseResponse(release) => writer.constructed(
            application(
                if matches!(value, Apdu::ReleaseRequest(_)) {
                    2
                } else {
                    3
                },
                true,
            ),
            LengthForm::Definite,
            |w| {
                if let Some(reason) = release.reason {
                    w.unsigned_u64(context(0, false), u64::from(reason))?;
                }
                write_information(w, &release.information)
            },
        )?,
        Apdu::Abort(abort) => {
            writer.constructed(application(4, true), LengthForm::Definite, |w| {
                w.unsigned_u64(
                    context(0, false),
                    if abort.source == AbortSource::User {
                        0
                    } else {
                        1
                    },
                )?;
                write_information(w, &abort.information)
            })?
        }
    }
    let bytes = writer.finish()?;
    decode(&bytes, limits, validation)?;
    Ok(bytes)
}
