//! X.225 §§6.3.7, 8.2, 8.3.1/4/5/6/7/9/10/11 wire subset.
//!
//! Input is exactly one complete TSDU, after COTP reassembly. Decoding borrows
//! every value and allocates nothing. Unknown extensions consume the same
//! cumulative parameter/work budgets as recognized fields. LI is not BER.

use bytes::Bytes;

use crate::error::ProtocolError;

/// Decode resource limits, independent of negotiated protocol TSDU sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum source TSDU size.
    pub max_tsdu_bytes: usize,
    /// Maximum opaque user-data field.
    pub max_user_data_bytes: usize,
    /// Cumulative source bytes across calls sharing this budget.
    pub max_input_bytes: usize,
    /// Cumulative parameter headers, including nested and ignored extensions.
    pub max_parameters: usize,
    /// Cumulative source traversal work in bytes.
    pub max_work: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_tsdu_bytes: 1024 * 1024,
            max_user_data_bytes: 1024 * 1024 - 4,
            max_input_bytes: 2 * 1024 * 1024,
            max_parameters: 256,
            max_work: 4 * 1024 * 1024,
        }
    }
}

/// Consumption is never reset implicitly after successful or failed decoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Source lengths admitted, including malformed TSDUs.
    pub input_bytes: usize,
    /// Parameter headers visited.
    pub parameters: usize,
    /// Bytes traversed, including parent and nested parameter spans.
    pub work: usize,
}

/// Caller-owned cumulative decode quota; all parsed values borrow the source.
#[derive(Debug)]
pub struct DecodeBudget {
    limits: Limits,
    usage: Usage,
}

impl DecodeBudget {
    /// Create a fresh budget only at an explicit caller-defined boundary.
    pub fn new(limits: Limits) -> Result<Self, ProtocolError> {
        if limits.max_tsdu_bytes < 4 {
            return Err(ProtocolError::InvalidConfiguration(
                "session TSDU limit is below four octets",
            ));
        }
        Ok(Self {
            limits,
            usage: Usage::default(),
        })
    }

    /// Return attempted work, including failed decodes.
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    fn work(&mut self, count: usize) -> Result<(), ProtocolError> {
        charge(
            &mut self.usage.work,
            count,
            self.limits.max_work,
            "session decode work",
        )
    }
}

/// Independent encoding quotas; decoding does not consume these counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeLimits {
    /// Maximum size of one encoded TSDU.
    pub max_tsdu_bytes: usize,
    /// Maximum opaque user-data field.
    pub max_user_data_bytes: usize,
    /// Cumulative output across all encodes sharing a budget.
    pub max_output_bytes: usize,
    /// Cumulative measuring and writing work.
    pub max_work: usize,
}

impl Default for EncodeLimits {
    fn default() -> Self {
        Self {
            max_tsdu_bytes: 1024 * 1024,
            max_user_data_bytes: 1024 * 1024 - 4,
            max_output_bytes: 2 * 1024 * 1024,
            max_work: 16 * 1024 * 1024,
        }
    }
}

/// Independent cumulative output and work quota for encoding.
#[derive(Debug)]
pub struct EncodeBudget {
    limits: EncodeLimits,
    output_bytes: usize,
    work: usize,
}

impl EncodeBudget {
    /// Output and work limits cover all encodes sharing this instance.
    pub fn new(limits: EncodeLimits) -> Result<Self, ProtocolError> {
        if limits.max_tsdu_bytes < 4 {
            return Err(ProtocolError::InvalidConfiguration(
                "session TSDU limit is below four octets",
            ));
        }
        Ok(Self {
            limits,
            output_bytes: 0,
            work: 0,
        })
    }

    /// Total committed output capacity, including later failed encodes.
    pub const fn output_bytes(&self) -> usize {
        self.output_bytes
    }
}

/// CN/AC parameters. Absent and zero-LI optional selectors normalize to None.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Connection<'a> {
    /// Supported version bits (bit 0 = v1, bit 1 = v2); absence defaults to v1.
    pub versions: u8,
    /// Functional units from §8.3.1.16. Duplex alone is 0x0002.
    pub requirements: u16,
    /// Peer advertises ability to receive extended concatenation.
    pub extended_concatenation: bool,
    /// Proposed maxima in initiator→responder and responder→initiator order.
    /// Zero denotes unlimited; local memory quotas remain independent.
    pub max_tsdu: [u16; 2],
    /// Calling session selector, at most 16 octets.
    pub calling_selector: Option<&'a [u8]>,
    /// Called (CN) or responding (AC) session selector, at most 16 octets.
    pub called_selector: Option<&'a [u8]>,
    /// Session-user reference, opaque to the session state machine.
    pub user_reference: Option<&'a [u8]>,
    /// Common connection reference, at most 64 octets.
    pub common_reference: Option<&'a [u8]>,
    /// Additional connection reference information, at most four octets.
    pub additional_reference: Option<&'a [u8]>,
    /// Recognized parameters requiring an unimplemented functional procedure.
    pub unsupported_parameters: bool,
    /// Session-user data; CN permits at most 10240 without overflow.
    pub user_data: &'a [u8],
}

impl<'a> Connection<'a> {
    /// Explicit version-2/duplex offer; no inferred IEC edition or selectors.
    pub const fn duplex_v2(user_data: &'a [u8]) -> Self {
        Self {
            versions: 2,
            requirements: 2,
            extended_concatenation: false,
            max_tsdu: [0, 0],
            calling_selector: None,
            called_selector: None,
            user_reference: None,
            common_reference: None,
            additional_reference: None,
            unsupported_parameters: false,
            user_data,
        }
    }
}

/// Refusal content from §8.3.5; only reason 2 can carry session-user data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal<'a> {
    /// Optional called session-user reference, at most 64 octets.
    pub user_reference: Option<&'a [u8]>,
    /// Optional common connection reference, at most 64 octets.
    pub common_reference: Option<&'a [u8]>,
    /// Optional additional connection information, at most four octets.
    pub additional_reference: Option<&'a [u8]>,
    /// Defined codes: 0, 1, 2, or 129 through 134.
    pub reason: u8,
    /// False requests transport reuse, which this endpoint may decline.
    pub release_transport: bool,
    /// Protocol versions advertised by the responder; absent means v1.
    pub versions: u8,
    /// User requirements are permitted only for reason 2.
    pub requirements: Option<u16>,
    /// Opaque rejection data after reason 2.
    pub user_data: &'a [u8],
}

/// Abort reason flags are independent of the transport-disconnect bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Abort<'a> {
    /// False requests transport reuse; this implementation still closes it.
    pub release_transport: bool,
    /// User abort flag, permitting a user-data field.
    pub user_abort: bool,
    /// Protocol error flag, permitting reflected parameter bytes.
    pub protocol_error: bool,
    /// Unspecified reason flag.
    pub unspecified: bool,
    /// Declared implementation restriction flag.
    pub implementation_restriction: bool,
    /// At most nine reflected octets, only with protocol_error.
    pub reflected_parameters: &'a [u8],
    /// Opaque session-user data, only with user_abort.
    pub user_data: &'a [u8],
}

/// Decoded basic-concatenation TSDU. Data already includes the empty GT prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spdu<'a> {
    /// CN, identifier 13.
    Connect(Connection<'a>),
    /// AC, identifier 14.
    Accept(Connection<'a>),
    /// RF, identifier 12.
    Refuse(Refusal<'a>),
    /// FN, identifier 9.
    Finish {
        /// Transport-reuse request is optional and defaults to release.
        release_transport: bool,
        /// Opaque release request data.
        user_data: &'a [u8],
    },
    /// DN, identifier 10.
    Disconnect(&'a [u8]),
    /// AB, identifier 25.
    Abort(Abort<'a>),
    /// AA, identifier 26, no parameters.
    AbortAccept,
    /// GT followed by DT (01 00 01 00), then nonempty user information.
    Data(&'a [u8]),
    /// An empty standalone category-0 prefix has no token event (Table A.1 note 2).
    EmptyGiveTokens,
}

struct Parameters<'a> {
    source: &'a [u8],
    offset: usize,
    previous: Option<u8>,
}
impl<'a> Parameters<'a> {
    fn new(source: &'a [u8]) -> Self {
        Self {
            source,
            offset: 0,
            previous: None,
        }
    }
    fn next(&mut self, budget: &mut DecodeBudget) -> Result<Option<(u8, &'a [u8])>, ProtocolError> {
        if self.offset == self.source.len() {
            return Ok(None);
        }
        charge(
            &mut budget.usage.parameters,
            1,
            budget.limits.max_parameters,
            "session parameters",
        )?;
        let start = self.offset;
        let id = self.source[self.offset];
        self.offset += 1;
        if self.previous.is_some_and(|last| id <= last) {
            return Err(ProtocolError::InvalidSession(
                "parameters are duplicated or out of order",
            ));
        }
        self.previous = Some(id);
        let length = read_length(self.source, &mut self.offset)?;
        let end = self
            .offset
            .checked_add(length)
            .ok_or(ProtocolError::InvalidSession("parameter length overflow"))?;
        let value = self
            .source
            .get(self.offset..end)
            .ok_or(ProtocolError::Truncated {
                offset: self.offset,
            })?;
        self.offset = end;
        budget.work(end - start)?;
        Ok(Some((id, value)))
    }
}

/// Decode one complete TSDU, with no partial result on malformed suffixes.
pub fn decode_tsdu<'a>(
    input: &'a [u8],
    budget: &mut DecodeBudget,
) -> Result<Spdu<'a>, ProtocolError> {
    limit(
        input.len(),
        budget.limits.max_tsdu_bytes,
        "session TSDU bytes",
    )?;
    charge(
        &mut budget.usage.input_bytes,
        input.len(),
        budget.limits.max_input_bytes,
        "session input bytes",
    )?;
    budget.work(input.len())?;
    let (id, body, consumed) = header(input)?;
    if id == 1 {
        let mut prefix = Parameters::new(body);
        while let Some((id, value)) = prefix.next(budget)? {
            match id {
                16 if value.is_empty() || (one(value)? & 0x55) == 0 => {}
                16 => return Err(ProtocolError::UnsupportedSession("token management")),
                _ => extension(id)?,
            }
        }
        if consumed == input.len() {
            return Ok(Spdu::EmptyGiveTokens);
        }
        let (data_id, data_body, data_header) = header(&input[consumed..])?;
        if data_id != 1 {
            return Err(ProtocolError::InvalidSession(
                "unsupported basic concatenation after GT",
            ));
        }
        let mut parameters = Parameters::new(data_body);
        while let Some((id, value)) = parameters.next(budget)? {
            if id == 25 && value.is_empty() {
                continue;
            }
            if id == 25 {
                return Err(ProtocolError::UnsupportedSession("segmented session data"));
            }
            extension(id)?;
        }
        let data = &input[consumed + data_header..];
        if data.is_empty() {
            return Err(ProtocolError::InvalidSession(
                "DT user information is absent",
            ));
        }
        limit(
            data.len(),
            budget.limits.max_user_data_bytes,
            "session user data",
        )?;
        return Ok(Spdu::Data(data));
    }
    if consumed != input.len() {
        return Err(ProtocolError::TrailingData { offset: consumed });
    }
    let result = match id {
        13 | 14 => decode_connection(id, body, budget)?,
        12 => decode_refusal(body, budget)?,
        9 | 10 => {
            let (release_transport, user_data) = decode_release(id, body, budget)?;
            if id == 9 {
                Spdu::Finish {
                    release_transport,
                    user_data,
                }
            } else {
                Spdu::Disconnect(user_data)
            }
        }
        25 => Spdu::Abort(decode_abort(body, budget)?),
        26 => {
            let mut parameters = Parameters::new(body);
            while let Some((id, _)) = parameters.next(budget)? {
                extension(id)?;
            }
            Spdu::AbortAccept
        }
        _ => return Err(ProtocolError::UnsupportedSpdu(id)),
    };
    validate_user_data(result, budget.limits.max_user_data_bytes)?;
    Ok(result)
}

fn decode_connection<'a>(
    id: u8,
    body: &'a [u8],
    budget: &mut DecodeBudget,
) -> Result<Spdu<'a>, ProtocolError> {
    let mut value = Connection {
        versions: 1,
        requirements: 0x0349,
        ..Connection::duplex_v2(&[])
    };
    let mut data_kind = None;
    let mut parameters = Parameters::new(body);
    while let Some((field, bytes)) = parameters.next(budget)? {
        if bytes.is_empty() {
            continue;
        }
        match field {
            1 => {
                let mut reference = Parameters::new(bytes);
                while let Some((field, bytes)) = reference.next(budget)? {
                    if bytes.is_empty() {
                        continue;
                    }
                    match field {
                        10 if id == 13 => {
                            limit(bytes.len(), 64, "session user reference")?;
                            value.user_reference = Some(bytes);
                        }
                        9 if id == 14 => {
                            limit(bytes.len(), 64, "session user reference")?;
                            value.user_reference = Some(bytes);
                        }
                        11 => {
                            limit(bytes.len(), 64, "session common reference")?;
                            value.common_reference = Some(bytes);
                        }
                        12 => {
                            limit(bytes.len(), 4, "session additional reference")?;
                            value.additional_reference = Some(bytes);
                        }
                        _ => extension(field)?,
                    }
                }
            }
            5 => {
                let mut options = Parameters::new(bytes);
                let (mut has_options, mut has_version) = (false, false);
                while let Some((field, bytes)) = options.next(budget)? {
                    match field {
                        19 => {
                            value.extended_concatenation = one(bytes)? & 1 != 0;
                            has_options = true;
                        }
                        22 => {
                            value.versions = one(bytes)? & 3;
                            has_version = true;
                        }
                        21 if bytes.is_empty() => {}
                        21 => {
                            if bytes.len() != 4 {
                                return Err(ProtocolError::InvalidSession(
                                    "TSDU maximum needs four octets",
                                ));
                            }
                            value.max_tsdu = [
                                u16::from_be_bytes([bytes[0], bytes[1]]),
                                u16::from_be_bytes([bytes[2], bytes[3]]),
                            ];
                        }
                        26 if bytes.is_empty() => {}
                        26 => {
                            one(bytes)?;
                        } // No tokens exist with duplex alone.
                        23 | 55..=58 => value.unsupported_parameters |= !bytes.is_empty(),
                        _ => extension(field)?,
                    }
                }
                if !has_options || !has_version {
                    return Err(ProtocolError::InvalidSession(
                        "Connect/Accept Item lacks mandatory options or version",
                    ));
                }
            }
            20 => value.requirements = two(bytes)? & 0x1fff,
            51 => {
                limit(bytes.len(), 16, "session selector")?;
                value.calling_selector = Some(bytes);
            }
            52 => {
                limit(bytes.len(), 16, "session selector")?;
                value.called_selector = Some(bytes);
            }
            16 if id == 14 => value.unsupported_parameters |= one(bytes)? & 0x55 != 0,
            25 if id == 14 => value.unsupported_parameters = true,
            60 if id == 13 => value.unsupported_parameters = true,
            193 | 194 => {
                if field == 194 && id != 13 {
                    return Err(ProtocolError::InvalidSession(
                        "extended user data only belongs to CN",
                    ));
                }
                if data_kind.replace(field).is_some() {
                    return Err(ProtocolError::InvalidSession(
                        "both user-data encodings are present",
                    ));
                }
                value.user_data = bytes;
            }
            _ => extension(field)?,
        }
    }
    if value.requirements & 3 == 0 || (id == 14 && value.requirements & 3 == 3) {
        return Err(ProtocolError::InvalidSession(
            "connection requires a valid duplex selection",
        ));
    }
    if id == 13 {
        if data_kind == Some(194) {
            if value.versions & 1 != 0 || !(513..=10240).contains(&value.user_data.len()) {
                return Err(ProtocolError::InvalidSession(
                    "CN extended data requires v2-only offer and 513..10240 octets",
                ));
            }
        } else {
            limit(value.user_data.len(), 512, "CN normal user data")?;
        }
    } else if value.versions & 1 != 0 || value.versions & 2 == 0 {
        limit(value.user_data.len(), 512, "v1 AC user data")?;
    }
    Ok(if id == 13 {
        Spdu::Connect(value)
    } else {
        Spdu::Accept(value)
    })
}

fn decode_refusal<'a>(
    body: &'a [u8],
    budget: &mut DecodeBudget,
) -> Result<Spdu<'a>, ProtocolError> {
    let mut refusal = Refusal {
        user_reference: None,
        common_reference: None,
        additional_reference: None,
        reason: 0,
        release_transport: true,
        versions: 1,
        requirements: None,
        user_data: &[],
    };
    let mut parameters = Parameters::new(body);
    while let Some((id, value)) = parameters.next(budget)? {
        if value.is_empty() {
            continue;
        }
        match id {
            1 => {
                let mut reference = Parameters::new(value);
                while let Some((id, value)) = reference.next(budget)? {
                    if value.is_empty() {
                        continue;
                    }
                    match id {
                        9 => {
                            limit(value.len(), 64, "session user reference")?;
                            refusal.user_reference = Some(value);
                        }
                        11 => {
                            limit(value.len(), 64, "session common reference")?;
                            refusal.common_reference = Some(value);
                        }
                        12 => {
                            limit(value.len(), 4, "session additional reference")?;
                            refusal.additional_reference = Some(value);
                        }
                        _ => extension(id)?,
                    }
                }
            }
            17 => refusal.release_transport = one(value)? & 1 != 0,
            20 => refusal.requirements = Some(two(value)? & 0x1fff),
            22 => refusal.versions = one(value)? & 3,
            25 => return Err(ProtocolError::UnsupportedSession("segmented refusal")),
            50 => {
                refusal.reason = value[0];
                refusal.user_data = &value[1..];
            }
            _ => extension(id)?,
        }
    }
    validate_refusal(refusal)?;
    Ok(Spdu::Refuse(refusal))
}

fn decode_release<'a>(
    kind: u8,
    body: &'a [u8],
    budget: &mut DecodeBudget,
) -> Result<(bool, &'a [u8]), ProtocolError> {
    let (mut release, mut data) = (true, &[][..]);
    let mut parameters = Parameters::new(body);
    while let Some((id, value)) = parameters.next(budget)? {
        if value.is_empty() {
            continue;
        }
        match id {
            17 if kind == 9 => release = one(value)? & 1 != 0,
            25 => return Err(ProtocolError::UnsupportedSession("segmented release")),
            193 => data = value,
            _ => extension(id)?,
        }
    }
    Ok((release, data))
}

fn decode_abort<'a>(body: &'a [u8], budget: &mut DecodeBudget) -> Result<Abort<'a>, ProtocolError> {
    let mut abort = Abort {
        release_transport: true,
        user_abort: false,
        protocol_error: false,
        unspecified: false,
        implementation_restriction: false,
        reflected_parameters: &[],
        user_data: &[],
    };
    let mut has_transport = false;
    let mut parameters = Parameters::new(body);
    while let Some((id, value)) = parameters.next(budget)? {
        match id {
            17 => {
                let flags = one(value)?;
                has_transport = true;
                abort.release_transport = flags & 1 != 0;
                abort.user_abort = flags & 2 != 0;
                abort.protocol_error = flags & 4 != 0;
                abort.unspecified = flags & 8 != 0;
                abort.implementation_restriction = flags & 16 != 0;
            }
            25 if !value.is_empty() => {
                return Err(ProtocolError::UnsupportedSession("segmented abort"))
            }
            25 => {}
            49 => abort.reflected_parameters = value,
            193 => abort.user_data = value,
            _ => extension(id)?,
        }
    }
    if !has_transport {
        return Err(ProtocolError::InvalidSession(
            "AB lacks mandatory transport-disconnect parameter",
        ));
    }
    validate_abort(abort)?;
    Ok(abort)
}

fn extension(id: u8) -> Result<(), ProtocolError> {
    match id {
        // Annex B handling is explicitly implementation-defined, unlike unknown extensions.
        0 | 2 | 8 | 13 | 14 | 18 | 28..=32 | 40 | 44 | 45 | 48 | 64 | 65 | 72..=75 | 77 | 78 => {
            Err(ProtocolError::UnsupportedSession("T.62 parameter"))
        }
        1 | 5 | 9..=12 | 15..=17 | 19..=27 | 33 | 41 | 42 | 46 | 49..=58 | 60 | 193 | 194 => Err(
            ProtocolError::InvalidSession("recognized parameter in wrong SPDU or group"),
        ),
        _ => Ok(()), // Annex A.4.3.1.1 requires ignoring unknown extensions.
    }
}

fn header(input: &[u8]) -> Result<(u8, &[u8], usize), ProtocolError> {
    let id = *input
        .first()
        .ok_or(ProtocolError::Truncated { offset: 0 })?;
    let mut offset = 1;
    let length = read_length(input, &mut offset)?;
    let end = offset
        .checked_add(length)
        .ok_or(ProtocolError::InvalidSession("SPDU length overflow"))?;
    Ok((
        id,
        input
            .get(offset..end)
            .ok_or(ProtocolError::Truncated { offset })?,
        end,
    ))
}
fn read_length(input: &[u8], offset: &mut usize) -> Result<usize, ProtocolError> {
    let first = *input
        .get(*offset)
        .ok_or(ProtocolError::Truncated { offset: *offset })?;
    *offset += 1;
    if first != 255 {
        return Ok(usize::from(first));
    }
    let bytes = input
        .get(*offset..*offset + 2)
        .ok_or(ProtocolError::Truncated { offset: *offset })?;
    *offset += 2;
    let length = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
    if length < 255 {
        return Err(ProtocolError::InvalidSession("noncanonical three-octet LI"));
    }
    Ok(length)
}
fn one(bytes: &[u8]) -> Result<u8, ProtocolError> {
    match bytes {
        [value] => Ok(*value),
        _ => Err(ProtocolError::InvalidSession(
            "expected one-octet parameter",
        )),
    }
}
fn two(bytes: &[u8]) -> Result<u16, ProtocolError> {
    match bytes {
        [hi, lo] => Ok(u16::from_be_bytes([*hi, *lo])),
        _ => Err(ProtocolError::InvalidSession(
            "expected two-octet parameter",
        )),
    }
}
fn limit(value: usize, maximum: usize, resource: &'static str) -> Result<(), ProtocolError> {
    if value > maximum {
        Err(ProtocolError::LimitExceeded {
            resource,
            limit: maximum,
        })
    } else {
        Ok(())
    }
}
fn charge(
    value: &mut usize,
    amount: usize,
    maximum: usize,
    resource: &'static str,
) -> Result<(), ProtocolError> {
    *value = value
        .checked_add(amount)
        .filter(|next| *next <= maximum)
        .ok_or(ProtocolError::LimitExceeded {
            resource,
            limit: maximum,
        })?;
    Ok(())
}
fn validate_abort(abort: Abort<'_>) -> Result<(), ProtocolError> {
    limit(
        abort.reflected_parameters.len(),
        9,
        "AB reflected parameter bytes",
    )?;
    if !abort.reflected_parameters.is_empty() && !abort.protocol_error {
        return Err(ProtocolError::InvalidSession(
            "AB reflection without protocol error",
        ));
    }
    if !abort.user_data.is_empty() && !abort.user_abort {
        return Err(ProtocolError::InvalidSession(
            "AB user data without user-abort flag",
        ));
    }
    Ok(())
}
fn validate_refusal(refusal: Refusal<'_>) -> Result<(), ProtocolError> {
    if !matches!(refusal.reason, 0..=2 | 129..=134) {
        return Err(ProtocolError::InvalidSession("reserved RF reason"));
    }
    if refusal.reason != 2 && (!refusal.user_data.is_empty() || refusal.requirements.is_some()) {
        return Err(ProtocolError::InvalidSession(
            "RF data or requirements without reason 2",
        ));
    }
    Ok(())
}
fn validate_user_data(spdu: Spdu<'_>, maximum: usize) -> Result<(), ProtocolError> {
    let data = match spdu {
        Spdu::Connect(value) | Spdu::Accept(value) => value.user_data,
        Spdu::Refuse(value) => value.user_data,
        Spdu::Finish { user_data, .. } | Spdu::Disconnect(user_data) | Spdu::Data(user_data) => {
            user_data
        }
        Spdu::Abort(value) => value.user_data,
        Spdu::AbortAccept | Spdu::EmptyGiveTokens => &[],
    };
    limit(data.len(), maximum, "session user data")
}

struct Writer {
    output: Option<Vec<u8>>,
    length: usize,
}
impl Writer {
    fn put(&mut self, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.length = self
            .length
            .checked_add(bytes.len())
            .ok_or(ProtocolError::InvalidSession("encoded size overflow"))?;
        if let Some(output) = &mut self.output {
            output.extend_from_slice(bytes);
        }
        Ok(())
    }
    fn length(&mut self, length: usize) -> Result<(), ProtocolError> {
        let value = u16::try_from(length)
            .map_err(|_| ProtocolError::InvalidSession("parameter body exceeds 65535 octets"))?;
        if value < 255 {
            self.put(&[value as u8])
        } else {
            self.put(&[255])?;
            self.put(&value.to_be_bytes())
        }
    }
    fn field(&mut self, id: u8, value: &[u8]) -> Result<(), ProtocolError> {
        self.put(&[id])?;
        self.length(value.len())?;
        self.put(value)
    }
    fn optional(
        &mut self,
        id: u8,
        value: Option<&[u8]>,
        maximum: usize,
    ) -> Result<(), ProtocolError> {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            limit(value.len(), maximum, "session optional field")?;
            self.field(id, value)?;
        }
        Ok(())
    }
}

/// Encode canonical ascending parameters after reserving the complete output.
/// The first measuring pass allocates nothing; each pass has bounded field count.
pub fn encode_tsdu(spdu: Spdu<'_>, budget: &mut EncodeBudget) -> Result<Bytes, ProtocolError> {
    validate_user_data(spdu, budget.limits.max_user_data_bytes)?;
    let mut measured = Writer {
        output: None,
        length: 0,
    };
    write_tsdu(spdu, &mut measured)?;
    limit(
        measured.length,
        budget.limits.max_tsdu_bytes,
        "session TSDU bytes",
    )?;
    charge(
        &mut budget.output_bytes,
        measured.length,
        budget.limits.max_output_bytes,
        "session output bytes",
    )?;
    let work = measured
        .length
        // Both top-level passes measure the body; optional reference groups
        // themselves have sizing/emission passes. Eight output lengths cover
        // every traversal without allocating temporary parameter buffers.
        .checked_mul(8)
        .ok_or(ProtocolError::LimitExceeded {
            resource: "session encode work",
            limit: budget.limits.max_work,
        })?;
    charge(
        &mut budget.work,
        work,
        budget.limits.max_work,
        "session encode work",
    )?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(measured.length)
        .map_err(|_| ProtocolError::AllocationFailed)?;
    let mut writer = Writer {
        output: Some(output),
        length: 0,
    };
    write_tsdu(spdu, &mut writer)?;
    writer
        .output
        .map(Bytes::from)
        .ok_or(ProtocolError::InvalidSession("encoding output is absent"))
}

/// Validate local wire syntax before changing state, without allocating or
/// consuming an encoding budget. Encoding still reserves its independent quota.
pub(super) fn validate_outgoing(spdu: Spdu<'_>) -> Result<(), ProtocolError> {
    write_tsdu(
        spdu,
        &mut Writer {
            output: None,
            length: 0,
        },
    )
}

fn write_tsdu(spdu: Spdu<'_>, writer: &mut Writer) -> Result<(), ProtocolError> {
    if let Spdu::Data(data) = spdu {
        if data.is_empty() {
            return Err(ProtocolError::InvalidSession(
                "DT user information is absent",
            ));
        }
        writer.put(&[1, 0, 1, 0])?;
        return writer.put(data);
    }
    let id = match spdu {
        Spdu::Connect(_) => 13,
        Spdu::Accept(_) => 14,
        Spdu::Refuse(_) => 12,
        Spdu::Finish { .. } => 9,
        Spdu::Disconnect(_) => 10,
        Spdu::Abort(_) => 25,
        Spdu::AbortAccept => 26,
        Spdu::EmptyGiveTokens => 1,
        Spdu::Data(_) => {
            return Err(ProtocolError::InvalidSession(
                "unexpected data encoder path",
            ))
        }
    };
    let mut measured = Writer {
        output: None,
        length: 0,
    };
    write_body(spdu, &mut measured)?;
    writer.put(&[id])?;
    writer.length(measured.length)?;
    write_body(spdu, writer)
}
fn write_body(spdu: Spdu<'_>, writer: &mut Writer) -> Result<(), ProtocolError> {
    match spdu {
        Spdu::Connect(connection) | Spdu::Accept(connection) => {
            write_connection(connection, matches!(spdu, Spdu::Connect(_)), writer)
        }
        Spdu::Refuse(refusal) => {
            validate_refusal(refusal)?;
            if refusal.versions == 0
                || refusal.versions & !3 != 0
                || refusal
                    .requirements
                    .is_some_and(|value| value & !0x1fff != 0)
            {
                return Err(ProtocolError::InvalidSession(
                    "reserved bits in locally generated refusal",
                ));
            }
            let references = Connection {
                user_reference: refusal.user_reference,
                common_reference: refusal.common_reference,
                additional_reference: refusal.additional_reference,
                ..Connection::duplex_v2(&[])
            };
            let mut measured = Writer {
                output: None,
                length: 0,
            };
            write_reference(references, false, &mut measured)?;
            if measured.length != 0 {
                writer.put(&[1])?;
                writer.length(measured.length)?;
                write_reference(references, false, writer)?;
            }
            writer.field(17, &[u8::from(refusal.release_transport)])?;
            if let Some(requirements) = refusal.requirements {
                writer.field(20, &requirements.to_be_bytes())?;
            }
            writer.field(22, &[refusal.versions & 3])?;
            writer.put(&[50])?;
            writer.length(
                refusal
                    .user_data
                    .len()
                    .checked_add(1)
                    .ok_or(ProtocolError::InvalidSession("RF data size overflow"))?,
            )?;
            writer.put(&[refusal.reason])?;
            writer.put(refusal.user_data)
        }
        Spdu::Finish {
            release_transport,
            user_data,
        } => {
            writer.field(17, &[u8::from(release_transport)])?;
            writer.optional(193, Some(user_data), 65535)
        }
        Spdu::Disconnect(data) => writer.optional(193, Some(data), 65535),
        Spdu::Abort(abort) => {
            validate_abort(abort)?;
            let flags = u8::from(abort.release_transport)
                | (u8::from(abort.user_abort) << 1)
                | (u8::from(abort.protocol_error) << 2)
                | (u8::from(abort.unspecified) << 3)
                | (u8::from(abort.implementation_restriction) << 4);
            writer.field(17, &[flags])?;
            writer.optional(49, Some(abort.reflected_parameters), 9)?;
            writer.optional(193, Some(abort.user_data), 65535)
        }
        Spdu::AbortAccept | Spdu::EmptyGiveTokens => Ok(()),
        Spdu::Data(_) => Err(ProtocolError::InvalidSession(
            "DT cannot be encoded as a parameter body",
        )),
    }
}
fn write_connection(
    value: Connection<'_>,
    connect: bool,
    writer: &mut Writer,
) -> Result<(), ProtocolError> {
    if value.unsupported_parameters {
        return Err(ProtocolError::UnsupportedSession(
            "unrepresented connection parameters",
        ));
    }
    if value.versions & !3 != 0 || value.versions == 0 || value.requirements & !0x1fff != 0 {
        return Err(ProtocolError::InvalidSession(
            "reserved bits in locally generated connection",
        ));
    }
    if value.requirements & 3 == 0 || (!connect && value.requirements & 3 == 3) {
        return Err(ProtocolError::InvalidSession(
            "connection requires a valid duplex selection",
        ));
    }
    let mut reference = Writer {
        output: None,
        length: 0,
    };
    write_reference(value, connect, &mut reference)?;
    if reference.length != 0 {
        writer.put(&[1])?;
        writer.length(reference.length)?;
        write_reference(value, connect, writer)?;
    }
    let options_length = if value.max_tsdu == [0, 0] { 6 } else { 12 };
    writer.put(&[5, options_length])?;
    writer.field(19, &[u8::from(value.extended_concatenation)])?;
    if value.max_tsdu != [0, 0] {
        let first = value.max_tsdu[0].to_be_bytes();
        let second = value.max_tsdu[1].to_be_bytes();
        writer.field(21, &[first[0], first[1], second[0], second[1]])?;
    }
    writer.field(22, &[value.versions])?;
    writer.field(20, &value.requirements.to_be_bytes())?;
    writer.optional(51, value.calling_selector, 16)?;
    writer.optional(52, value.called_selector, 16)?;
    let kind = if connect && value.user_data.len() > 512 {
        if value.versions != 2 {
            return Err(ProtocolError::InvalidSession(
                "extended CN data cannot offer v1",
            ));
        }
        limit(value.user_data.len(), 10240, "CN extended user data")?;
        194
    } else {
        if value.versions & 1 != 0 || value.versions & 2 == 0 {
            limit(value.user_data.len(), 512, "v1 user data")?;
        }
        193
    };
    writer.optional(kind, Some(value.user_data), 65535)
}
fn write_reference(
    value: Connection<'_>,
    connect: bool,
    writer: &mut Writer,
) -> Result<(), ProtocolError> {
    writer.optional(if connect { 10 } else { 9 }, value.user_reference, 64)?;
    writer.optional(11, value.common_reference, 64)?;
    writer.optional(12, value.additional_reference, 4)
}
