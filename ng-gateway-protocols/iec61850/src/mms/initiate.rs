//! MMS Initiate request/response syntax and explicitly bounded client negotiation.
//! Public ASN.1 uses signed Integer8/16/32 fields; the wire DTO preserves them,
//! while operational negotiation rejects unusable negative or zero resource limits.
//! A peer's called-service list is its own capability advertisement, not the
//! intersection with the calling service bitmap. Service CBBs are announced;
//! Parameter CBBs are negotiated (ISO/IEC TR 13345:1994 public preview).

use crate::{
    asn1::{bit_string, children, context, ordered, BitStringValue, DecodeBudget},
    ber::{Class, Element, EncodeLimits, LengthForm, Writer},
    error::ProtocolError,
};
use bytes::Bytes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Request,
    Response,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Initiate<'a> {
    pub kind: Kind,
    pub local_detail: Option<i32>,
    pub max_outstanding_calling: i16,
    pub max_outstanding_called: i16,
    pub nesting_level: Option<i8>,
    pub version: i16,
    pub parameter_support: BitStringValue<'a>,
    pub services_supported: BitStringValue<'a>,
}
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_capability_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_capability_bytes: 32,
        }
    }
}
/// Decode one complete Initiate-RequestPDU or Initiate-ResponsePDU.
pub fn decode<'a>(
    bytes: &'a [u8],
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Initiate<'a>, ProtocolError> {
    let root = budget.parse(bytes)?;
    decode_element(root, limits, budget)
}
pub fn decode_element<'a>(
    root: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Initiate<'a>, ProtocolError> {
    let kind = match root.tag {
        tag if tag == context(8, true) => Kind::Request,
        tag if tag == context(9, true) => Kind::Response,
        other => {
            return Err(ProtocolError::UnsupportedMms {
                kind: "Initiate PDU",
                tag: other.number,
            })
        }
    };
    let tag = root.tag;
    let fields = children(root, tag)?;
    budget.work(fields.len())?;
    let mut local_detail = None;
    let mut calling = None;
    let mut called = None;
    let mut nesting_level = None;
    let mut detail = None;
    let mut previous = None;
    for element in fields {
        if element.tag.class != Class::Context {
            return Err(ProtocolError::InvalidMms("Initiate field class"));
        }
        ordered(&mut previous, element.tag.number)?;
        match element.tag.number {
            0 => {
                local_detail = Some(
                    i32::try_from(element.integer_i128()?)
                        .map_err(|_| ProtocolError::InvalidMms("local detail exceeds Integer32"))?,
                )
            }
            1 => {
                calling =
                    Some(i16::try_from(element.integer_i128()?).map_err(|_| {
                        ProtocolError::InvalidMms("calling limit exceeds Integer16")
                    })?)
            }
            2 => {
                called = Some(
                    i16::try_from(element.integer_i128()?)
                        .map_err(|_| ProtocolError::InvalidMms("called limit exceeds Integer16"))?,
                )
            }
            3 => {
                nesting_level = Some(
                    i8::try_from(element.integer_i128()?)
                        .map_err(|_| ProtocolError::InvalidMms("nesting level exceeds Integer8"))?,
                )
            }
            4 => detail = Some(element),
            tag => {
                return Err(ProtocolError::UnsupportedMms {
                    kind: "Initiate extension field",
                    tag,
                })
            }
        }
    }
    let fields = children(
        detail.ok_or(ProtocolError::InvalidMms("missing Initiate detail"))?,
        context(4, true),
    )?;
    budget.work(fields.len())?;
    let mut version = None;
    let mut parameter_support = None;
    let mut services_supported = None;
    let mut previous = None;
    for element in fields {
        if element.tag.class != Class::Context {
            return Err(ProtocolError::InvalidMms("Initiate detail field class"));
        }
        ordered(&mut previous, element.tag.number)?;
        match element.tag.number {
            0 => {
                version = Some(
                    i16::try_from(element.integer_i128()?)
                        .map_err(|_| ProtocolError::InvalidMms("version exceeds Integer16"))?,
                )
            }
            1 => {
                parameter_support = Some(bit_string(&element, limits.max_capability_bytes, budget)?)
            }
            2 => {
                services_supported =
                    Some(bit_string(&element, limits.max_capability_bytes, budget)?)
            }
            tag => {
                return Err(ProtocolError::UnsupportedMms {
                    kind: "Initiate detail extension",
                    tag,
                })
            }
        }
    }
    Ok(Initiate {
        kind,
        local_detail,
        max_outstanding_calling: calling
            .ok_or(ProtocolError::InvalidMms("missing calling limit"))?,
        max_outstanding_called: called.ok_or(ProtocolError::InvalidMms("missing called limit"))?,
        nesting_level,
        version: version.ok_or(ProtocolError::InvalidMms("missing MMS version"))?,
        parameter_support: parameter_support
            .ok_or(ProtocolError::InvalidMms("missing parameter support"))?,
        services_supported: services_supported
            .ok_or(ProtocolError::InvalidMms("missing service support"))?,
    })
}
/// Encode without resetting either BER output or subsequent schema validation budgets.
pub fn encode(
    value: &Initiate<'_>,
    limits: Limits,
    encoding: EncodeLimits,
    validation: &mut DecodeBudget,
) -> Result<Bytes, ProtocolError> {
    let mut writer = Writer::new(encoding)?;
    writer.constructed(
        context(if value.kind == Kind::Request { 8 } else { 9 }, true),
        LengthForm::Definite,
        |w| {
            if let Some(detail) = value.local_detail {
                w.integer_i128(context(0, false), i128::from(detail))?;
            }
            w.integer_i128(context(1, false), i128::from(value.max_outstanding_calling))?;
            w.integer_i128(context(2, false), i128::from(value.max_outstanding_called))?;
            if let Some(level) = value.nesting_level {
                w.integer_i128(context(3, false), i128::from(level))?;
            }
            w.constructed(context(4, true), LengthForm::Definite, |w| {
                w.integer_i128(context(0, false), i128::from(value.version))?;
                w.bit_string(context(1, false), value.parameter_support.as_bits()?)?;
                w.bit_string(context(2, false), value.services_supported.as_bits()?)
            })
        },
    )?;
    let bytes = writer.finish()?;
    decode(&bytes, limits, validation)?;
    Ok(bytes)
}
/// Calling-client service kinds currently supported by the typed request codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    GetNameList,
    Read,
    Write,
    GetVariableAccessAttributes,
    GetNamedVariableListAttributes,
    /// Attributes of a named type, preserving its VMD, domain or association scope.
    GetNamedTypeAttributes,
}
impl Service {
    pub const fn tag(self) -> u32 {
        match self {
            Self::GetNameList => 1,
            Self::Read => 4,
            Self::Write => 5,
            Self::GetVariableAccessAttributes => 6,
            Self::GetNamedVariableListAttributes => 12,
            Self::GetNamedTypeAttributes => 15,
        }
    }
    pub const fn support_bit(self) -> usize {
        self.tag() as usize
    }
}

/// MMS parameter conformance building blocks in Initiate bit order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParameterCbb {
    Str1,
    Str2,
    Vnam,
    Valt,
    Vlis,
}

impl ParameterCbb {
    pub const fn support_bit(self) -> usize {
        match self {
            Self::Str1 => 0,
            Self::Str2 => 1,
            Self::Vnam => 2,
            Self::Valt => 3,
            Self::Vlis => 7,
        }
    }
}

const INFORMATION_REPORT_SUPPORT_BIT: usize = 79;

/// Exact calling-side MMS capabilities; no unsupported service is advertised.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallingCapabilities {
    parameters: [u8; 2],
    services: [u8; 11],
}

impl CallingCapabilities {
    pub fn parameter(mut self, capability: ParameterCbb) -> Self {
        let bit = capability.support_bit();
        self.parameters[bit / 8] |= 0x80 >> (bit % 8);
        self
    }

    pub fn service(mut self, service: Service) -> Self {
        let bit = service.support_bit();
        self.services[bit / 8] |= 0x80 >> (bit % 8);
        self
    }

    /// This client accepts unconfirmed InformationReport messages from the peer.
    pub fn information_reports(mut self) -> Self {
        let bit = INFORMATION_REPORT_SUPPORT_BIT;
        self.services[bit / 8] |= 0x80 >> (bit % 8);
        self
    }

    /// Eleven negotiated ParameterSupportOptions bits.
    pub const fn parameter_bytes(self) -> [u8; 2] {
        self.parameters
    }

    /// Eighty-five announced ServiceSupportOptions bits.
    pub const fn service_bytes(self) -> [u8; 11] {
        self.services
    }
}
/// Host ceilings and explicit policy for omitted optional negotiation values.
/// Missing peer size/nesting values are rejected; no IEC edition default is guessed.
#[derive(Clone, Copy, Debug)]
pub struct NegotiationLimits {
    pub max_pdu_bytes: usize,
    pub max_outstanding_calling: u16,
    pub max_outstanding_called: u16,
    pub max_nesting: u8,
    pub max_capability_bytes: usize,
}
impl Default for NegotiationLimits {
    fn default() -> Self {
        Self {
            max_pdu_bytes: 65_000,
            max_outstanding_calling: 16,
            max_outstanding_called: 16,
            max_nesting: 32,
            max_capability_bytes: 32,
        }
    }
}
/// Immutable operational limits for this one association, with owned capability bits.
#[derive(Debug)]
pub struct Negotiated {
    receive_pdu_bytes: usize,
    send_pdu_bytes: usize,
    max_outstanding_calling: u16,
    max_outstanding_called: u16,
    max_nesting: u8,
    parameters: Bytes,
    services: Bytes,
}
impl Negotiated {
    /// Incoming MMS frame bound derived from this client's actual offer.
    pub const fn receive_pdu_bytes(&self) -> usize {
        self.receive_pdu_bytes
    }
    /// Outgoing MMS frame bound derived from the peer and the host ceiling.
    pub const fn send_pdu_bytes(&self) -> usize {
        self.send_pdu_bytes
    }
    /// Maximum confirmed requests concurrently outstanding in the calling direction.
    pub const fn max_outstanding_calling(&self) -> u16 {
        self.max_outstanding_calling
    }
    /// Maximum requests in the reverse direction; unconfirmed reports are distinct.
    pub const fn max_outstanding_called(&self) -> u16 {
        self.max_outstanding_called
    }
    /// Selected data nesting bound, also limited by the local decoder policy.
    pub const fn max_nesting(&self) -> u8 {
        self.max_nesting
    }

    pub fn from_response(
        proposed: &Initiate<'_>,
        response: &Initiate<'_>,
        limits: NegotiationLimits,
    ) -> Result<Self, ProtocolError> {
        if proposed.kind != Kind::Request || response.kind != Kind::Response {
            return Err(ProtocolError::InvalidMms("Initiate direction mismatch"));
        }
        if proposed.version != 1 || response.version != proposed.version {
            return Err(ProtocolError::InvalidMms(
                "MMS version 1 was not mutually selected",
            ));
        }
        let size = |value: Option<i32>| -> Result<usize, ProtocolError> {
            let value = value.ok_or(ProtocolError::InvalidMms(
                "peer/local PDU size requires explicit engineering policy when omitted",
            ))?;
            usize::try_from(value)
                .ok()
                .filter(|value| *value > 0)
                .ok_or(ProtocolError::InvalidMms("nonpositive MMS PDU limit"))
        };
        let receive_pdu_bytes = size(proposed.local_detail)?;
        let send_pdu_bytes = size(response.local_detail)?;
        if limits.max_pdu_bytes == 0 || receive_pdu_bytes > limits.max_pdu_bytes {
            return Err(ProtocolError::InvalidConfiguration(
                "local MMS PDU offer exceeds host limit",
            ));
        }
        let calling = u16::try_from(response.max_outstanding_calling)
            .map_err(|_| ProtocolError::InvalidMms("negative calling window"))?;
        let called = u16::try_from(response.max_outstanding_called)
            .map_err(|_| ProtocolError::InvalidMms("negative called window"))?;
        if calling == 0
            || calling > limits.max_outstanding_calling
            || response.max_outstanding_calling > proposed.max_outstanding_calling
            || called > limits.max_outstanding_called
            || response.max_outstanding_called > proposed.max_outstanding_called
        {
            return Err(ProtocolError::InvalidMms("negotiated outstanding window exceeds proposal/host bound or cannot issue requests"));
        }
        let proposed_nesting = proposed
            .nesting_level
            .ok_or(ProtocolError::InvalidMms("local nesting limit omitted"))?;
        let nesting = response
            .nesting_level
            .ok_or(ProtocolError::InvalidMms("peer nesting limit omitted"))?;
        let nesting = u8::try_from(nesting)
            .ok()
            .filter(|value| {
                *value > 0
                    && *value <= limits.max_nesting
                    && i16::from(*value) <= i16::from(proposed_nesting)
            })
            .ok_or(ProtocolError::InvalidMms(
                "negotiated nesting exceeds proposal/host bound",
            ))?;
        let proposed_bits = proposed.parameter_support.as_bits()?;
        let selected_bits = response.parameter_support.as_bits()?;
        if proposed_bits.bytes().len() > limits.max_capability_bytes
            || selected_bits.bytes().len() > limits.max_capability_bytes
        {
            return Err(ProtocolError::LimitExceeded {
                resource: "MMS negotiated capability bytes",
                limit: limits.max_capability_bytes,
            });
        }
        for bit in 0..selected_bits.len() {
            if selected_bits.bit(bit) == Some(true) && proposed_bits.bit(bit) != Some(true) {
                return Err(ProtocolError::InvalidMms(
                    "peer selected an unproposed parameter capability",
                ));
            }
        }
        let parameters = owned_bits(&response.parameter_support, limits.max_capability_bytes)?;
        // Called services describe the peer independently of calling services.
        let services = owned_bits(&response.services_supported, limits.max_capability_bytes)?;
        Ok(Self {
            receive_pdu_bytes,
            send_pdu_bytes: send_pdu_bytes.min(limits.max_pdu_bytes),
            max_outstanding_calling: calling,
            max_outstanding_called: called,
            max_nesting: nesting,
            parameters,
            services,
        })
    }
    pub fn supports(&self, service: Service) -> bool {
        bit(&self.services, service.support_bit())
    }
    pub fn supports_parameter(&self, index: usize) -> bool {
        bit(&self.parameters, index)
    }

    pub fn supports_information_reports(&self) -> bool {
        bit(&self.services, INFORMATION_REPORT_SUPPORT_BIT)
    }
}
fn bit(bytes: &[u8], index: usize) -> bool {
    bytes
        .get(index / 8)
        .is_some_and(|byte| byte & (0x80 >> (index % 8)) != 0)
}
fn owned_bits(value: &BitStringValue<'_>, max: usize) -> Result<Bytes, ProtocolError> {
    let bits = value.as_bits()?;
    if bits.bytes().len() > max {
        return Err(ProtocolError::LimitExceeded {
            resource: "MMS retained capability bytes",
            limit: max,
        });
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(bits.bytes().len())
        .map_err(|_| ProtocolError::AllocationFailed)?;
    bytes.extend_from_slice(bits.bytes());
    if let Some(last) = bytes.last_mut() {
        *last &= 0xff << bits.unused_bits();
    }
    Ok(Bytes::from(bytes))
}
