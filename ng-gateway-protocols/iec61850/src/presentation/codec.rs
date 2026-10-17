//! X.226 §8.2 exact tags and §8.4 user-data encoding.
//! CP and CPA share SET tags: their Session service primitive is required input.
//! Standalone simply-encoded data is raw contents, not an APPLICATION 0 TLV.

use crate::{
    asn1::{
        application, bit_string, children, context, encode_embedded, explicit, oid, ordered,
        string_octets, universal, DecodeBudget, EmbeddedValue, ObjectIdentifier,
    },
    ber::{BitString, Class, Element, EncodeLimits, LengthForm, Writer},
    error::ProtocolError,
};
use bytes::Bytes;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_contexts: usize,
    pub max_negotiation_bit_bytes: usize,
    pub max_transfer_syntaxes: usize,
    pub max_pdvs: usize,
    pub max_selector_bytes: usize,
    pub max_oid_bytes: usize,
    pub max_user_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_contexts: 16,
            max_negotiation_bit_bytes: 32,
            max_transfer_syntaxes: 8,
            max_pdvs: 256,
            max_selector_bytes: 16,
            max_oid_bytes: 128,
            max_user_bytes: 1024 * 1024,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Context<'a> {
    pub id: i128,
    pub abstract_syntax: ObjectIdentifier<'a>,
    pub transfer_syntaxes: Vec<ObjectIdentifier<'a>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextResult<'a> {
    Accepted(ObjectIdentifier<'a>),
    UserRejected,
    ProviderRejected(u8),
}
#[derive(Debug, PartialEq, Eq)]
pub struct Pdv<'a> {
    pub transfer_syntax: Option<ObjectIdentifier<'a>>,
    pub context_id: i128,
    pub value: EmbeddedValue<'a>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum UserData<'a> {
    Simple(Cow<'a, [u8]>),
    Fully(Vec<Pdv<'a>>),
}
#[derive(Debug, PartialEq, Eq)]
pub struct ConnectRequest<'a> {
    pub version_one: bool,
    pub calling_selector: Option<Cow<'a, [u8]>>,
    pub called_selector: Option<Cow<'a, [u8]>>,
    pub contexts: Vec<Context<'a>>,
    pub user_session_requirements: Option<u16>,
    pub user_data: Option<UserData<'a>>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct ConnectAccept<'a> {
    pub responding_selector: Option<Cow<'a, [u8]>>,
    pub results: Vec<ContextResult<'a>>,
    pub user_session_requirements: Option<u16>,
    pub user_data: Option<UserData<'a>>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct ConnectReject<'a> {
    pub version_one: bool,
    pub responding_selector: Option<Cow<'a, [u8]>>,
    pub results: Vec<ContextResult<'a>>,
    pub provider_reason: Option<u8>,
    pub user_data: Option<UserData<'a>>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct UserAbort<'a> {
    pub contexts: Vec<(i128, ObjectIdentifier<'a>)>,
    pub user_data: Option<UserData<'a>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderAbort {
    pub reason: Option<u8>,
    pub event: Option<u8>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Ppdu<'a> {
    ConnectRequest(ConnectRequest<'a>),
    ConnectAccept(ConnectAccept<'a>),
    ConnectReject(ConnectReject<'a>),
    UserAbort(UserAbort<'a>),
    ProviderAbort(ProviderAbort),
    Data(UserData<'a>),
}
/// Caller-supplied session mapping; never infer service state from a BER tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    ConnectRequest,
    ConnectAccepted,
    ConnectRejected,
    Abort,
    Data { simple: bool },
}
fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "Presentation",
        reason,
    }
}
fn unsupported(feature: &'static str) -> ProtocolError {
    ProtocolError::UnsupportedAssociation {
        layer: "Presentation",
        feature,
    }
}
fn check(count: usize, max: usize, resource: &'static str) -> Result<(), ProtocolError> {
    if count > max {
        Err(ProtocolError::LimitExceeded {
            resource,
            limit: max,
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
    check(
        el.primitive()?.len(),
        limits.max_oid_bytes,
        "Presentation OID bytes",
    )?;
    oid(el, budget)
}
fn octets<'a>(
    el: &Element<'a>,
    max: usize,
    budget: &mut DecodeBudget,
) -> Result<Cow<'a, [u8]>, ProtocolError> {
    string_octets(el, max, budget)
}
fn version(
    el: &Element<'_>,
    offer: bool,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<bool, ProtocolError> {
    let owned = bit_string(el, limits.max_negotiation_bit_bytes, budget)?;
    let bits = owned.as_bits()?;
    budget.work(bits.len())?;
    if !offer && (1..bits.len()).any(|bit| bits.bit(bit) == Some(true)) {
        return Err(invalid("unknown negotiated presentation version"));
    }
    Ok(bits.bit(0) == Some(true))
}
fn session_requirements(
    el: &Element<'_>,
    offer: bool,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<u16, ProtocolError> {
    let owned = bit_string(el, limits.max_negotiation_bit_bytes, budget)?;
    let bits = owned.as_bits()?;
    budget.work(bits.len())?;
    let mut value = 0;
    for index in 0..bits.len() {
        if bits.bit(index) != Some(true) {
            continue;
        }
        if index > 12 {
            if !offer {
                return Err(invalid("unknown negotiated session functional unit"));
            }
        } else {
            value |= 1 << index;
        }
    }
    Ok(value)
}
fn kernel_requirements(
    el: &Element<'_>,
    offer: bool,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<(), ProtocolError> {
    let owned = bit_string(el, limits.max_negotiation_bit_bytes, budget)?;
    let bits = owned.as_bits()?;
    budget.work(bits.len())?;
    if bits.bit(0) == Some(true) || bits.bit(1) == Some(true) {
        return Err(unsupported(
            "context-management or restoration functional unit",
        ));
    }
    if !offer && (2..bits.len()).any(|bit| bits.bit(bit) == Some(true)) {
        return Err(invalid("unknown negotiated presentation functional unit"));
    }
    Ok(())
}
/// Decode one service value, sharing the budget with any embedded ACSE decode.
pub fn decode<'a>(
    bytes: &'a [u8],
    service: Service,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Ppdu<'a>, ProtocolError> {
    if service == (Service::Data { simple: true }) {
        check(bytes.len(), limits.max_user_bytes, "Presentation user data")?;
        budget.raw(bytes)?;
        return Ok(Ppdu::Data(UserData::Simple(Cow::Borrowed(bytes))));
    }
    let root = budget.parse(bytes)?;
    match service {
        Service::ConnectRequest => connect(root, true, limits, budget),
        Service::ConnectAccepted => connect(root, false, limits, budget),
        Service::ConnectRejected => reject(root, limits, budget).map(Ppdu::ConnectReject),
        Service::Abort => abort(root, limits, budget),
        Service::Data { .. } => {
            let data = user_data(root, limits, budget)?;
            if matches!(data, UserData::Simple(_)) {
                return Err(invalid("simple wrapper on full-encoding session data"));
            }
            Ok(Ppdu::Data(data))
        }
    }
}
fn connect<'a>(
    root: Element<'a>,
    offer: bool,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Ppdu<'a>, ProtocolError> {
    let outer = children(root, universal(17, true))?;
    budget.work(outer.len())?;
    let mut mode = false;
    let mut normal = None;
    for el in outer {
        match el.tag {
            tag if tag == context(0, true) => {
                if mode {
                    return Err(invalid("duplicate mode-selector"));
                }
                let parts = children(el, context(0, true))?;
                let mut found = false;
                for part in parts {
                    budget.work(1)?;
                    if part.tag == context(0, false) {
                        if found {
                            return Err(invalid("duplicate mode value"));
                        }
                        if part.integer_i128()? != 1 {
                            return Err(unsupported("X.410 presentation mode"));
                        }
                        found = true;
                    } else if !offer {
                        return Err(invalid("unknown mode-selector field"));
                    }
                }
                if !found {
                    return Err(invalid("missing mode value"));
                }
                mode = true;
            }
            tag if tag == context(2, true) => {
                if normal.replace(el).is_some() {
                    return Err(invalid("duplicate normal-mode parameters"));
                }
            }
            tag if tag.class == Class::Context && matches!(tag.number, 0..=2) => {
                return Err(unsupported("non-normal presentation parameters"))
            }
            _ if offer => {}
            _ => return Err(invalid("unknown CPA parameter")),
        }
    }
    if !mode {
        return Err(invalid("missing mode-selector"));
    }
    let fields = children(
        normal.ok_or(invalid("missing normal-mode parameters"))?,
        context(2, true),
    )?;
    let mut previous = None;
    let mut version_one = true;
    let mut calling_selector = None;
    let mut other_selector = None;
    let mut contexts = Vec::new();
    let mut results = Vec::new();
    let mut user_session_requirements = None;
    let mut data = None;
    for el in fields {
        budget.work(1)?;
        if el.tag.class == Class::Application && matches!(el.tag.number, 0 | 1) {
            ordered(&mut previous, 32)?;
            data = Some(user_data(el, limits, budget)?);
            continue;
        }
        let known = if offer {
            matches!(el.tag.number, 0 | 1 | 2 | 4 | 6 | 8 | 9)
        } else {
            matches!(el.tag.number, 0 | 3 | 5 | 8 | 9)
        };
        if el.tag.class != Class::Context || !known {
            if offer {
                continue;
            }
            return Err(invalid("unknown CPA normal parameter"));
        }
        ordered(&mut previous, el.tag.number)?;
        match el.tag.number {
            0 => version_one = version(&el, offer, limits, budget)?,
            1 => calling_selector = Some(octets(&el, limits.max_selector_bytes, budget)?),
            2 | 3 => other_selector = Some(octets(&el, limits.max_selector_bytes, budget)?),
            4 => contexts = context_list(el, limits, budget)?,
            5 => results = result_list(el, limits, budget)?,
            6 => return Err(unsupported("default presentation context")),
            8 => kernel_requirements(&el, offer, limits, budget)?,
            9 => {
                user_session_requirements = Some(session_requirements(&el, offer, limits, budget)?)
            }
            _ => return Err(invalid("normal parameter")),
        }
    }
    if offer {
        Ok(Ppdu::ConnectRequest(ConnectRequest {
            version_one,
            calling_selector,
            called_selector: other_selector,
            contexts,
            user_session_requirements,
            user_data: data,
        }))
    } else {
        if !version_one {
            return Err(unsupported("negotiated presentation version other than 1"));
        }
        Ok(Ppdu::ConnectAccept(ConnectAccept {
            responding_selector: other_selector,
            results,
            user_session_requirements,
            user_data: data,
        }))
    }
}
fn context_list<'a>(
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Vec<Context<'a>>, ProtocolError> {
    let items = children(el, context(4, true))?;
    check(items.len(), limits.max_contexts, "Presentation contexts")?;
    if items.is_empty() {
        return Err(invalid("empty proposed context list"));
    }
    let mut contexts: Vec<Context<'a>> = budget.vector(items.len())?;
    for item in items {
        let fields = children(item, universal(16, true))?;
        budget.work(fields.len() + contexts.len())?;
        let mut fields = fields.into_iter();
        let id = fields.next().ok_or(invalid("missing context identifier"))?;
        if id.tag != universal(2, false) {
            return Err(invalid("context identifier tag"));
        }
        let id = id.integer_i128()?;
        if id % 2 == 0 || contexts.iter().any(|context| context.id == id) {
            return Err(invalid("proposed identifiers must be unique odd integers"));
        }
        let syntax = fields.next().ok_or(invalid("missing abstract syntax"))?;
        if syntax.tag != universal(6, false) {
            return Err(invalid("abstract syntax tag"));
        }
        let abstract_syntax = bounded_oid(&syntax, limits, budget)?;
        let syntaxes = children(
            fields
                .next()
                .ok_or(invalid("missing transfer syntax list"))?,
            universal(16, true),
        )?;
        if fields.next().is_some() || syntaxes.is_empty() {
            return Err(invalid("context fields or empty transfer syntax list"));
        }
        check(
            syntaxes.len(),
            limits.max_transfer_syntaxes,
            "Presentation transfer syntaxes",
        )?;
        let mut transfer_syntaxes = budget.vector(syntaxes.len())?;
        for syntax in syntaxes {
            if syntax.tag != universal(6, false) {
                return Err(invalid("transfer syntax tag"));
            }
            transfer_syntaxes.push(bounded_oid(&syntax, limits, budget)?);
        }
        contexts.push(Context {
            id,
            abstract_syntax,
            transfer_syntaxes,
        });
    }
    Ok(contexts)
}
fn result_list<'a>(
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Vec<ContextResult<'a>>, ProtocolError> {
    let items = children(el, context(5, true))?;
    check(
        items.len(),
        limits.max_contexts,
        "Presentation context results",
    )?;
    if items.is_empty() {
        return Err(invalid("empty context result list"));
    }
    let mut results = budget.vector(items.len())?;
    for item in items {
        let fields = children(item, universal(16, true))?;
        budget.work(fields.len())?;
        let mut previous = None;
        let mut result = None;
        let mut syntax = None;
        let mut reason = None;
        for field in fields {
            if field.tag.class != Class::Context || field.tag.constructed {
                return Err(invalid("context result field tag"));
            }
            ordered(&mut previous, field.tag.number)?;
            match field.tag.number {
                0 => result = Some(field.integer_i128()?),
                1 => syntax = Some(bounded_oid(&field, limits, budget)?),
                2 => reason = Some(field.unsigned_u64()?),
                _ => return Err(invalid("unknown context result field")),
            }
        }
        results.push(match (result, syntax, reason) {
            (Some(0), Some(syntax), None) => ContextResult::Accepted(syntax),
            (Some(1), None, None) => ContextResult::UserRejected,
            (Some(2), None, Some(reason @ 0..=3)) => ContextResult::ProviderRejected(reason as u8),
            _ => return Err(invalid("context result fields do not match the result")),
        });
    }
    Ok(results)
}
fn user_data<'a>(
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<UserData<'a>, ProtocolError> {
    if el.tag.class == Class::Application && el.tag.number == 0 {
        return Ok(UserData::Simple(octets(
            &el,
            limits.max_user_bytes,
            budget,
        )?));
    }
    let items = children(el, application(1, true))?;
    check(items.len(), limits.max_pdvs, "Presentation PDVs")?;
    if items.is_empty() {
        return Err(invalid("fully-encoded-data contains no PDV"));
    }
    let mut pdvs = budget.vector(items.len())?;
    for item in items {
        let fields = children(item, universal(16, true))?;
        budget.work(fields.len())?;
        let mut fields = fields.into_iter();
        let mut first = fields.next().ok_or(invalid("empty PDV"))?;
        let transfer_syntax = if first.tag == universal(6, false) {
            let syntax = bounded_oid(&first, limits, budget)?;
            first = fields.next().ok_or(invalid("missing PDV context"))?;
            Some(syntax)
        } else {
            None
        };
        if first.tag != universal(2, false) {
            return Err(invalid("PDV context tag"));
        }
        let context_id = first.integer_i128()?;
        let encoded = fields.next().ok_or(invalid("missing PDV value"))?;
        if fields.next().is_some() {
            return Err(invalid("extra PDV fields"));
        }
        let value = match encoded.tag {
            tag if tag == context(0, true) => {
                check(
                    encoded.encoded_len,
                    limits.max_user_bytes,
                    "Presentation PDV bytes",
                )?;
                EmbeddedValue::SingleAsn1(explicit(encoded)?)
            }
            tag if tag.class == Class::Context && tag.number == 1 => {
                EmbeddedValue::Octets(octets(&encoded, limits.max_user_bytes, budget)?)
            }
            tag if tag.class == Class::Context && tag.number == 2 => {
                EmbeddedValue::Bits(bit_string(&encoded, limits.max_user_bytes, budget)?)
            }
            _ => return Err(invalid("PDV encoding choice")),
        };
        pdvs.push(Pdv {
            transfer_syntax,
            context_id,
            value,
        });
    }
    Ok(UserData::Fully(pdvs))
}
fn reject<'a>(
    root: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<ConnectReject<'a>, ProtocolError> {
    let fields = children(root, universal(16, true))?;
    budget.work(fields.len())?;
    let mut previous = None;
    let mut version_one = true;
    let mut responding_selector = None;
    let mut results = Vec::new();
    let mut provider_reason = None;
    let mut data = None;
    for el in fields {
        if el.tag.class == Class::Application && matches!(el.tag.number, 0 | 1) {
            ordered(&mut previous, 32)?;
            data = Some(user_data(el, limits, budget)?);
            continue;
        }
        if el.tag.class != Class::Context {
            return Err(invalid("CPR field class"));
        }
        ordered(&mut previous, el.tag.number)?;
        match el.tag.number {
            0 => version_one = version(&el, false, limits, budget)?,
            3 => responding_selector = Some(octets(&el, limits.max_selector_bytes, budget)?),
            5 => results = result_list(el, limits, budget)?,
            7 => return Err(unsupported("default presentation context result")),
            10 if !el.tag.constructed => {
                let reason = el.unsigned_u64()?;
                if reason > 7 {
                    return Err(invalid("CPR provider reason"));
                }
                provider_reason = Some(reason as u8);
            }
            _ => return Err(invalid("unknown CPR field")),
        }
    }
    if provider_reason.is_some() && data.is_some() {
        return Err(invalid("provider CPR must not carry user data"));
    }
    Ok(ConnectReject {
        version_one,
        responding_selector,
        results,
        provider_reason,
        user_data: data,
    })
}
fn abort<'a>(
    root: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Ppdu<'a>, ProtocolError> {
    if root.tag == universal(16, true) {
        let mut reason = None;
        let mut event = None;
        let mut previous = None;
        for el in children(root, universal(16, true))? {
            budget.work(1)?;
            if el.tag.class != Class::Context || el.tag.constructed {
                return Err(invalid("provider-abort field tag"));
            }
            ordered(&mut previous, el.tag.number)?;
            let value = el.unsigned_u64()?;
            match el.tag.number {
                0 if value <= 6 => reason = Some(value as u8),
                1 if value <= 32 => event = Some(value as u8),
                _ => return Err(invalid("provider-abort field")),
            }
        }
        return Ok(Ppdu::ProviderAbort(ProviderAbort { reason, event }));
    }
    let mut contexts = Vec::new();
    let mut data = None;
    let mut previous = None;
    for el in children(root, context(0, true))? {
        budget.work(1)?;
        if el.tag.class == Class::Application && matches!(el.tag.number, 0 | 1) {
            ordered(&mut previous, 32)?;
            data = Some(user_data(el, limits, budget)?);
            continue;
        }
        if el.tag != context(0, true) {
            return Err(invalid("user-abort field tag"));
        }
        ordered(&mut previous, 0)?;
        let items = children(el, context(0, true))?;
        check(
            items.len(),
            limits.max_contexts,
            "Presentation abort contexts",
        )?;
        contexts = budget.vector(items.len())?;
        for item in items {
            let fields = children(item, universal(16, true))?;
            budget.work(fields.len())?;
            let mut fields = fields.into_iter();
            let id = fields
                .next()
                .ok_or(invalid("missing abort context identifier"))?;
            let syntax = fields
                .next()
                .ok_or(invalid("missing abort transfer syntax"))?;
            if id.tag != universal(2, false)
                || syntax.tag != universal(6, false)
                || fields.next().is_some()
            {
                return Err(invalid("abort context fields"));
            }
            contexts.push((id.integer_i128()?, bounded_oid(&syntax, limits, budget)?));
        }
    }
    Ok(Ppdu::UserAbort(UserAbort {
        contexts,
        user_data: data,
    }))
}
fn write_user(writer: &mut Writer, user: &UserData<'_>) -> Result<(), ProtocolError> {
    match user {
        UserData::Simple(bytes) => writer.primitive(application(0, false), bytes),
        UserData::Fully(pdvs) => {
            writer.constructed(application(1, true), LengthForm::Definite, |w| {
                for pdv in pdvs {
                    w.constructed(universal(16, true), LengthForm::Definite, |w| {
                        if let Some(syntax) = &pdv.transfer_syntax {
                            w.primitive(universal(6, false), syntax.contents())?;
                        }
                        w.integer_i128(universal(2, false), pdv.context_id)?;
                        encode_embedded(w, &pdv.value)
                    })?;
                }
                Ok(())
            })
        }
    }
}
fn write_optional_user(
    writer: &mut Writer,
    data: &Option<UserData<'_>>,
) -> Result<(), ProtocolError> {
    match data {
        Some(data) => write_user(writer, data),
        None => Ok(()),
    }
}
fn write_results(writer: &mut Writer, results: &[ContextResult<'_>]) -> Result<(), ProtocolError> {
    if results.is_empty() {
        return Ok(());
    }
    writer.constructed(context(5, true), LengthForm::Definite, |w| {
        for result in results {
            w.constructed(universal(16, true), LengthForm::Definite, |w| {
                let value = match result {
                    ContextResult::Accepted(_) => 0,
                    ContextResult::UserRejected => 1,
                    ContextResult::ProviderRejected(_) => 2,
                };
                w.unsigned_u64(context(0, false), value)?;
                match result {
                    ContextResult::Accepted(oid) => w.primitive(context(1, false), oid.contents()),
                    ContextResult::UserRejected => Ok(()),
                    ContextResult::ProviderRejected(reason) => {
                        w.unsigned_u64(context(2, false), u64::from(*reason))
                    }
                }
            })?;
        }
        Ok(())
    })
}
fn write_session_requirements(
    writer: &mut Writer,
    requirements: Option<u16>,
) -> Result<(), ProtocolError> {
    if let Some(requirements) = requirements {
        if requirements > 0x1fff {
            return Err(invalid("unknown local session requirement"));
        }
        let bytes = requirements.reverse_bits().to_be_bytes();
        writer.bit_string(context(9, false), BitString::new(3, &bytes)?)?;
    }
    Ok(())
}
/// Bounded encoding plus schema validation. The service discriminator is checked
/// against the variant instead of silently encoding CP as CPA or wrapped simple data.
pub fn encode(
    value: &Ppdu<'_>,
    service: Service,
    limits: Limits,
    encoding: EncodeLimits,
    validation: &mut DecodeBudget,
) -> Result<Bytes, ProtocolError> {
    if let (Ppdu::Data(UserData::Simple(bytes)), Service::Data { simple: true }) = (value, service)
    {
        check(bytes.len(), encoding.max_output_bytes, "BER output bytes")?;
        check(bytes.len(), encoding.max_work, "Presentation encode work")?;
        decode(bytes, service, limits, validation)?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(bytes.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        owned.extend_from_slice(bytes);
        return Ok(Bytes::from(owned));
    }
    let mut writer = Writer::new(encoding)?;
    match (value, service) {
        (Ppdu::ConnectRequest(request), Service::ConnectRequest) => {
            writer.constructed(universal(17, true), LengthForm::Definite, |w| {
                w.constructed(context(0, true), LengthForm::Definite, |w| {
                    w.unsigned_u64(context(0, false), 1)
                })?;
                w.constructed(context(2, true), LengthForm::Definite, |w| {
                    if !request.version_one {
                        return Err(unsupported(
                            "locally offered presentation version other than 1",
                        ));
                    }
                    if let Some(selector) = &request.calling_selector {
                        w.primitive(context(1, false), selector)?;
                    }
                    if let Some(selector) = &request.called_selector {
                        w.primitive(context(2, false), selector)?;
                    }
                    if !request.contexts.is_empty() {
                        w.constructed(context(4, true), LengthForm::Definite, |w| {
                            for item in &request.contexts {
                                w.constructed(universal(16, true), LengthForm::Definite, |w| {
                                    w.integer_i128(universal(2, false), item.id)?;
                                    w.primitive(
                                        universal(6, false),
                                        item.abstract_syntax.contents(),
                                    )?;
                                    w.constructed(universal(16, true), LengthForm::Definite, |w| {
                                        for syntax in &item.transfer_syntaxes {
                                            w.primitive(universal(6, false), syntax.contents())?;
                                        }
                                        Ok(())
                                    })
                                })?;
                            }
                            Ok(())
                        })?;
                    }
                    write_session_requirements(w, request.user_session_requirements)?;
                    write_optional_user(w, &request.user_data)
                })
            })?
        }
        (Ppdu::ConnectAccept(accept), Service::ConnectAccepted) => {
            writer.constructed(universal(17, true), LengthForm::Definite, |w| {
                w.constructed(context(0, true), LengthForm::Definite, |w| {
                    w.unsigned_u64(context(0, false), 1)
                })?;
                w.constructed(context(2, true), LengthForm::Definite, |w| {
                    if let Some(selector) = &accept.responding_selector {
                        w.primitive(context(3, false), selector)?;
                    }
                    write_results(w, &accept.results)?;
                    write_session_requirements(w, accept.user_session_requirements)?;
                    write_optional_user(w, &accept.user_data)
                })
            })?
        }
        (Ppdu::ConnectReject(reject), Service::ConnectRejected) => {
            writer.constructed(universal(16, true), LengthForm::Definite, |w| {
                if !reject.version_one {
                    w.bit_string(context(0, false), BitString::new(0, &[])?)?;
                }
                if let Some(selector) = &reject.responding_selector {
                    w.primitive(context(3, false), selector)?;
                }
                write_results(w, &reject.results)?;
                if let Some(reason) = reject.provider_reason {
                    w.unsigned_u64(context(10, false), u64::from(reason))?;
                }
                write_optional_user(w, &reject.user_data)
            })?
        }
        (Ppdu::UserAbort(abort), Service::Abort) => {
            writer.constructed(context(0, true), LengthForm::Definite, |w| {
                if !abort.contexts.is_empty() {
                    w.constructed(context(0, true), LengthForm::Definite, |w| {
                        for (id, syntax) in &abort.contexts {
                            w.constructed(universal(16, true), LengthForm::Definite, |w| {
                                w.integer_i128(universal(2, false), *id)?;
                                w.primitive(universal(6, false), syntax.contents())
                            })?;
                        }
                        Ok(())
                    })?;
                }
                write_optional_user(w, &abort.user_data)
            })?
        }
        (Ppdu::ProviderAbort(abort), Service::Abort) => {
            writer.constructed(universal(16, true), LengthForm::Definite, |w| {
                if let Some(reason) = abort.reason {
                    w.unsigned_u64(context(0, false), u64::from(reason))?;
                }
                if let Some(event) = abort.event {
                    w.unsigned_u64(context(1, false), u64::from(event))?;
                }
                Ok(())
            })?
        }
        (Ppdu::Data(data @ UserData::Fully(_)), Service::Data { simple: false }) => {
            write_user(&mut writer, data)?
        }
        _ => return Err(invalid("PPDU and Session service disagree")),
    }
    let bytes = writer.finish()?;
    decode(&bytes, service, limits, validation)?;
    Ok(bytes)
}
