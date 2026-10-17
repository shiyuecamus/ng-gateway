//! RFC 1006 TPKT and COTP class-0 framing with explicit memory boundaries.
//!
//! This module carries only CR, CC, DT and DR TPDUs. It neither establishes an
//! application association nor implements expedited transport. Socket deadlines
//! belong to the owner; timeout or disconnect must discard its reassembler.

use bytes::{Bytes, BytesMut};

use crate::error::ProtocolError;

/// RFC 1006's default TPDU size when the size parameter is absent.
pub const DEFAULT_TPDU_BYTES: usize = 65_531;
/// Maximum complete TPKT frame, including its four-octet header.
pub const MAX_TPKT_BYTES: usize = 65_535;
const TPKT_HEADER_BYTES: usize = 4;
const MAX_SELECTOR_BYTES: usize = 32;

/// A negotiated standard size or the distinct RFC 1006 default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TpduSize {
    /// Absence of the C0 parameter denotes 65531, not 128 octets.
    #[default]
    Default,
    /// C0's standard exponent, validated as 7 through 13.
    Explicit(u8),
}

impl TpduSize {
    /// Obtain the total TPDU size, including the COTP header.
    pub fn bytes(self) -> Result<usize, ProtocolError> {
        match self {
            Self::Default => Ok(DEFAULT_TPDU_BYTES),
            Self::Explicit(exponent @ 7..=13) => Ok(1usize << exponent),
            Self::Explicit(_) => Err(ProtocolError::InvalidTransport(
                "C0 TPDU-size exponent is outside 7..13",
            )),
        }
    }

    /// Select the smaller supported size when answering a connection request.
    pub fn negotiate(self, local: Self) -> Result<Self, ProtocolError> {
        if self.bytes()? <= local.bytes()? {
            Ok(self)
        } else {
            Ok(local)
        }
    }

    /// Maximum payload in a DT with its three-octet class-0 header.
    pub fn max_payload(self) -> Result<usize, ProtocolError> {
        Ok(self.bytes()? - 3)
    }
}

/// Class-0 CR/CC fields. Selectors are opaque octets, not numeric identifiers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Connect {
    /// Zero in CR, the initiator's reference in CC.
    pub destination_reference: u16,
    /// Reference selected by this connection's sender.
    pub source_reference: u16,
    /// Explicit size parameter or RFC 1006's absent-parameter default.
    pub tpdu_size: TpduSize,
    /// Optional calling transport selector.
    pub calling_selector: Option<Bytes>,
    /// Optional called transport selector.
    pub called_selector: Option<Bytes>,
}

impl Connect {
    /// Validate a CC against the exact CR it answers.
    pub fn validate_confirmation(&self, request: &Self) -> Result<(), ProtocolError> {
        if request.destination_reference != 0 {
            return Err(ProtocolError::InvalidTransport(
                "CR destination reference must be zero",
            ));
        }
        if self.destination_reference != request.source_reference {
            return Err(ProtocolError::InvalidTransport(
                "CC destination reference does not match CR",
            ));
        }
        if self.tpdu_size.bytes()? > request.tpdu_size.bytes()? {
            return Err(ProtocolError::InvalidTransport(
                "CC increases the proposed TPDU size",
            ));
        }
        Ok(())
    }
}

/// Supported COTP class-0 TPDUs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tpdu {
    /// CR: request a class-0 connection.
    ConnectionRequest(Connect),
    /// CC: answer a connection request.
    ConnectionConfirm(Connect),
    /// DT: one complete or fragmented TSDU.
    Data {
        /// Marks the final segment of the TSDU.
        end_of_tsdu: bool,
        /// User data after the three-octet COTP header.
        payload: Bytes,
    },
    /// DR: connection refusal or disconnect indication.
    DisconnectRequest {
        /// The peer's connection reference.
        destination_reference: u16,
        /// The sender's connection reference.
        source_reference: u16,
        /// Transport disconnect reason octet.
        reason: u8,
    },
}

impl Tpdu {
    /// Decode one TPKT payload. Complete transport framing must precede this call.
    pub fn decode(bytes: Bytes) -> Result<Self, ProtocolError> {
        let length = usize::from(*bytes.first().ok_or(ProtocolError::InvalidTransport(
            "missing COTP length indicator",
        ))?);
        if length == 255 {
            return Err(ProtocolError::InvalidTransport(
                "reserved COTP length indicator",
            ));
        }
        let header_end = length + 1;
        let header = bytes
            .get(1..header_end)
            .ok_or(ProtocolError::InvalidTransport("COTP header is truncated"))?;
        let code = *header
            .first()
            .ok_or(ProtocolError::InvalidTransport("missing COTP code"))?;
        match code {
            0xe0 | 0xd0 => {
                let fields = header.get(1..6).ok_or(ProtocolError::InvalidTransport(
                    "CR/CC fixed fields are truncated",
                ))?;
                if fields[4] != 0 {
                    return Err(ProtocolError::InvalidTransport(
                        "only class 0 without transport options is supported",
                    ));
                }
                if header_end != bytes.len() {
                    return Err(ProtocolError::InvalidTransport(
                        "initial CR/CC user data is unsupported",
                    ));
                }
                let mut connect = Connect {
                    destination_reference: u16::from_be_bytes([fields[0], fields[1]]),
                    source_reference: u16::from_be_bytes([fields[2], fields[3]]),
                    ..Connect::default()
                };
                if code == 0xe0 && connect.destination_reference != 0 {
                    return Err(ProtocolError::InvalidTransport(
                        "CR destination reference must be zero",
                    ));
                }
                let mut offset = 7;
                let mut seen = [false; 256];
                while offset < header_end {
                    let parameter = bytes[offset];
                    let size = usize::from(
                        *bytes
                            .get(offset + 1)
                            .filter(|_| offset + 1 < header_end)
                            .ok_or(ProtocolError::InvalidTransport(
                                "COTP parameter length is missing",
                            ))?,
                    );
                    if seen[usize::from(parameter)] {
                        return Err(ProtocolError::InvalidTransport("duplicate COTP parameter"));
                    }
                    seen[usize::from(parameter)] = true;
                    let start = offset + 2;
                    let end = start + size;
                    if end > header_end {
                        return Err(ProtocolError::InvalidTransport(
                            "COTP parameter exceeds header",
                        ));
                    }
                    match parameter {
                        0xc0 => {
                            if size != 1 {
                                return Err(ProtocolError::InvalidTransport(
                                    "C0 parameter must have one octet",
                                ));
                            }
                            connect.tpdu_size = TpduSize::Explicit(bytes[start]);
                            connect.tpdu_size.bytes()?;
                        }
                        0xc1 | 0xc2 => {
                            if size > MAX_SELECTOR_BYTES {
                                return Err(ProtocolError::InvalidTransport(
                                    "transport selector exceeds 32 octets",
                                ));
                            }
                            let value = Some(bytes.slice(start..end));
                            if parameter == 0xc1 {
                                connect.calling_selector = value;
                            } else {
                                connect.called_selector = value;
                            }
                        }
                        0xc6 if size != 1 || bytes[start] != 0 => {
                            return Err(ProtocolError::InvalidTransport(
                                "expedited transport is unsupported",
                            ));
                        }
                        // X.224 variable parameters outside this class-0 subset do not
                        // change its fixed semantics. Framing and duplicates remain checked.
                        _ => {}
                    }
                    offset = end;
                }
                Ok(if code == 0xe0 {
                    Self::ConnectionRequest(connect)
                } else {
                    Self::ConnectionConfirm(connect)
                })
            }
            0xf0 => {
                if length != 2 {
                    return Err(ProtocolError::InvalidTransport(
                        "class-0 DT header must have length 2",
                    ));
                }
                // RFC 1006 requires senders to clear the low seven bits and receivers
                // to ignore them; they are not a TPDU sequence number in class 0.
                Ok(Self::Data {
                    end_of_tsdu: bytes[2] & 0x80 != 0,
                    payload: bytes.slice(header_end..),
                })
            }
            0x80 => {
                if length != 6 || header_end != bytes.len() {
                    return Err(ProtocolError::InvalidTransport("DR fixed length must be 6"));
                }
                Ok(Self::DisconnectRequest {
                    destination_reference: u16::from_be_bytes([bytes[2], bytes[3]]),
                    source_reference: u16::from_be_bytes([bytes[4], bytes[5]]),
                    reason: bytes[6],
                })
            }
            _ => Err(ProtocolError::UnsupportedTpdu(code)),
        }
    }

    /// Encode one TPDU and its TPKT header, enforcing the negotiated TPDU size.
    pub fn encode_tpkt(&self, negotiated: TpduSize) -> Result<Bytes, ProtocolError> {
        let max_tpdu_bytes = negotiated.bytes()?;
        let mut body = Vec::new();
        match self {
            Self::ConnectionRequest(connect) | Self::ConnectionConfirm(connect) => {
                if matches!(self, Self::ConnectionRequest(_)) && connect.destination_reference != 0
                {
                    return Err(ProtocolError::InvalidTransport(
                        "CR destination reference must be zero",
                    ));
                }
                connect.tpdu_size.bytes()?;
                body.extend_from_slice(&[
                    0,
                    if matches!(self, Self::ConnectionRequest(_)) {
                        0xe0
                    } else {
                        0xd0
                    },
                ]);
                body.extend_from_slice(&connect.destination_reference.to_be_bytes());
                body.extend_from_slice(&connect.source_reference.to_be_bytes());
                body.push(0);
                if let TpduSize::Explicit(exponent) = connect.tpdu_size {
                    body.extend_from_slice(&[0xc0, 1, exponent]);
                }
                for (parameter, selector) in [
                    (0xc1, &connect.calling_selector),
                    (0xc2, &connect.called_selector),
                ] {
                    if let Some(selector) = selector {
                        if selector.len() > MAX_SELECTOR_BYTES {
                            return Err(ProtocolError::InvalidTransport(
                                "transport selector exceeds 32 octets",
                            ));
                        }
                        body.extend_from_slice(&[parameter, selector.len() as u8]);
                        body.extend_from_slice(selector);
                    }
                }
                body[0] = (body.len() - 1) as u8;
            }
            Self::Data {
                end_of_tsdu,
                payload,
            } => {
                let size = payload
                    .len()
                    .checked_add(3)
                    .ok_or(ProtocolError::InvalidTransport("DT size overflow"))?;
                if size > max_tpdu_bytes {
                    return Err(ProtocolError::LimitExceeded {
                        resource: "TPDU bytes",
                        limit: max_tpdu_bytes,
                    });
                }
                body.try_reserve_exact(size)
                    .map_err(|_| ProtocolError::AllocationFailed)?;
                body.extend_from_slice(&[2, 0xf0, if *end_of_tsdu { 0x80 } else { 0 }]);
                body.extend_from_slice(payload);
            }
            Self::DisconnectRequest {
                destination_reference,
                source_reference,
                reason,
            } => {
                body.extend_from_slice(&[6, 0x80]);
                body.extend_from_slice(&destination_reference.to_be_bytes());
                body.extend_from_slice(&source_reference.to_be_bytes());
                body.push(*reason);
            }
        }
        let length = body.len() + TPKT_HEADER_BYTES;
        if length > MAX_TPKT_BYTES {
            return Err(ProtocolError::LimitExceeded {
                resource: "TPKT bytes",
                limit: MAX_TPKT_BYTES,
            });
        }
        let mut packet = Vec::new();
        packet
            .try_reserve_exact(length)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        packet.extend_from_slice(&[3, 0]);
        packet.extend_from_slice(&(length as u16).to_be_bytes());
        packet.extend_from_slice(&body);
        Ok(Bytes::from(packet))
    }
}

/// Incremental TPKT framing with a bound on all queued TCP bytes.
pub struct TpktDecoder {
    buffer: BytesMut,
    max_buffered_bytes: usize,
    max_tpdu_bytes: usize,
    poisoned: bool,
}

impl TpktDecoder {
    /// The receive quota must accommodate at least one minimum-size TPKT.
    pub fn new(max_buffered_bytes: usize, negotiated: TpduSize) -> Result<Self, ProtocolError> {
        if max_buffered_bytes < 7 {
            return Err(ProtocolError::InvalidConfiguration(
                "TPKT buffer must hold at least seven octets",
            ));
        }
        Ok(Self {
            buffer: BytesMut::new(),
            max_buffered_bytes,
            max_tpdu_bytes: negotiated.bytes()?,
            poisoned: false,
        })
    }

    /// Append one bounded socket read; an error poisons the connection decoder.
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), ProtocolError> {
        if self.poisoned {
            return Err(ProtocolError::Poisoned);
        }
        if self.buffer.len().saturating_add(bytes.len()) > self.max_buffered_bytes {
            self.poisoned = true;
            self.buffer.clear();
            return Err(ProtocolError::LimitExceeded {
                resource: "TPKT buffered bytes",
                limit: self.max_buffered_bytes,
            });
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    /// Return the next complete TPDU without copying its payload.
    pub fn next_packet(&mut self) -> Result<Option<Bytes>, ProtocolError> {
        if self.poisoned {
            return Err(ProtocolError::Poisoned);
        }
        let result = self.next_inner();
        if result.is_err() {
            self.poisoned = true;
            self.buffer.clear();
        }
        result
    }

    fn next_inner(&mut self) -> Result<Option<Bytes>, ProtocolError> {
        if self.buffer.len() < TPKT_HEADER_BYTES {
            return Ok(None);
        }
        if self.buffer[0] != 3 {
            return Err(ProtocolError::InvalidTransport("TPKT version is not 3"));
        }
        let length = usize::from(u16::from_be_bytes([self.buffer[2], self.buffer[3]]));
        if length < 7 {
            return Err(ProtocolError::InvalidTransport(
                "TPKT length is below seven octets",
            ));
        }
        if length > self.max_buffered_bytes {
            return Err(ProtocolError::LimitExceeded {
                resource: "TPKT buffered bytes",
                limit: self.max_buffered_bytes,
            });
        }
        if length - TPKT_HEADER_BYTES > self.max_tpdu_bytes {
            return Err(ProtocolError::LimitExceeded {
                resource: "TPDU bytes",
                limit: self.max_tpdu_bytes,
            });
        }
        if self.buffer.len() < length {
            return Ok(None);
        }
        let packet = self.buffer.split_to(length).freeze();
        Ok(Some(packet.slice(TPKT_HEADER_BYTES..)))
    }

    /// Apply a successfully validated CC's limit before receiving its data TPDUs.
    pub fn set_negotiated_size(&mut self, size: TpduSize) -> Result<(), ProtocolError> {
        if self.poisoned {
            return Err(ProtocolError::Poisoned);
        }
        self.max_tpdu_bytes = size.bytes()?;
        Ok(())
    }

    /// Bytes awaiting framing, excluding complete packets already delivered.
    pub fn buffered_bytes(&self) -> usize {
        self.buffer.len()
    }
}

/// Quotas for one TSDU, including empty non-final segments.
#[derive(Clone, Copy, Debug)]
pub struct TransportLimits {
    /// Maximum assembled payload bytes, including a single unfragmented TSDU.
    pub max_tsdu_bytes: usize,
    /// Maximum DT segments per TSDU; zero-length segments also count.
    pub max_segments: usize,
}

impl Default for TransportLimits {
    fn default() -> Self {
        Self {
            max_tsdu_bytes: 1024 * 1024,
            max_segments: 4096,
        }
    }
}

/// Bounded COTP DT reassembly. Completion consumes its partial state atomically.
pub struct Reassembler {
    limits: TransportLimits,
    parts: BytesMut,
    segments: usize,
    poisoned: bool,
}

impl Reassembler {
    /// Validate limits; deadlines are enforced by the owning connection.
    pub fn new(limits: TransportLimits) -> Result<Self, ProtocolError> {
        if limits.max_segments == 0 || limits.max_tsdu_bytes == 0 {
            return Err(ProtocolError::InvalidConfiguration(
                "reassembly quotas must be nonzero",
            ));
        }
        Ok(Self {
            limits,
            parts: BytesMut::new(),
            segments: 0,
            poisoned: false,
        })
    }

    /// Supply one DT payload. Single-segment and fragmented TSDUs share all limits.
    pub fn push(
        &mut self,
        end_of_tsdu: bool,
        payload: Bytes,
    ) -> Result<Option<Bytes>, ProtocolError> {
        if self.poisoned {
            return Err(ProtocolError::Poisoned);
        }
        let resource =
            if self.parts.len().saturating_add(payload.len()) > self.limits.max_tsdu_bytes {
                Some(("TSDU bytes", self.limits.max_tsdu_bytes))
            } else if self.segments >= self.limits.max_segments {
                Some(("TSDU segments", self.limits.max_segments))
            } else {
                None
            };
        if let Some((resource, limit)) = resource {
            self.poisoned = true;
            self.parts.clear();
            return Err(ProtocolError::LimitExceeded { resource, limit });
        }
        self.segments += 1;
        if self.segments == 1 && end_of_tsdu {
            self.segments = 0;
            return Ok(Some(payload));
        }
        self.parts.extend_from_slice(&payload);
        if end_of_tsdu {
            self.segments = 0;
            Ok(Some(self.parts.split().freeze()))
        } else {
            Ok(None)
        }
    }

    /// Discard partial state on timeout/disconnect. It cannot resume the old TSDU.
    pub fn discard(&mut self) {
        self.parts.clear();
        self.segments = 0;
        self.poisoned = true;
    }

    /// Whether a partial TSDU, including an empty segment, is awaiting completion.
    pub fn is_pending(&self) -> bool {
        self.segments != 0 && !self.poisoned
    }

    /// Bytes retained in the current incomplete TSDU.
    pub fn buffered_bytes(&self) -> usize {
        self.parts.len()
    }
}
