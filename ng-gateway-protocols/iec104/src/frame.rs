//! APCI layout follows IEC 60870-5-104:2006 clause5 and IEC TS60870-5-604:2016 table2.

use crate::asdu::{Asdu, Error as AsduError, IDENTIFIER_BYTES};
use bytes::BytesMut;
use std::fmt::{Display, Formatter, Result as FmtResult};

/// Four control octets plus start and length fields.
pub const HEADER_BYTES: usize = 6;
/// The length field includes control and ASDU octets, excluding start and length.
pub const MAX_DATA_BYTES: usize = 253;
/// One complete APDU has at most 255 on-wire octets.
pub const MAX_FRAME_BYTES: usize = MAX_DATA_BYTES + 2;
/// Fixed IEC104 control plus six-octet ASDU identifier envelope.
pub const MIN_INFORMATION_BYTES: usize = 12;

/// Framing failure cannot become a received, acknowledged application message.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// An application envelope retains its original native payload cause.
    #[error(transparent)]
    Asdu(#[from] AsduError),
    /// A TCP stream does not start with the required APDU delimiter.
    #[error("invalid IEC104 start octet {0:#04x}")]
    Start(u8),
    /// The advertised data size is outside the protocol's fixed range.
    #[error("invalid IEC104 data length {0}")]
    Length(usize),
    /// Control reserved bits or the U-function combination are invalid.
    #[error("invalid IEC104 control octets")]
    Control,
    /// An I-frame needs one complete ASDU; S/U frames cannot carry a payload.
    #[error("IEC104 frame format and payload length disagree")]
    Payload,
    /// A sequence is outside the 15-bit modulo domain.
    #[error("IEC104 sequence {0} exceeds 32767")]
    Sequence(u16),
}

/// A validated 15-bit transmission or receive sequence, independent of host queue counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sequence(u16);

impl TryFrom<u16> for Sequence {
    type Error = Error;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        if value >= 32768 {
            return Err(Error::Sequence(value));
        }
        Ok(Self(value))
    }
}

impl From<Sequence> for u16 {
    fn from(value: Sequence) -> Self {
        value.0
    }
}

impl Sequence {
    /// Advance one protocol sequence with its specified 15-bit wrap.
    pub fn next(self) -> Self {
        Self(self.0.wrapping_add(1) & 0x7fff)
    }
    /// Forward distance in the protocol's modulo domain.
    pub fn distance(self, to: Self) -> u16 {
        to.0.wrapping_sub(self.0) & 0x7fff
    }
}

/// Exactly one unnumbered STARTDT, STOPDT or TESTFR activation/confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Function {
    /// Start data transfer request.
    StartActivation,
    /// Start data transfer confirmation.
    StartConfirmation,
    /// Stop data transfer request.
    StopActivation,
    /// Stop data transfer confirmation.
    StopConfirmation,
    /// Idle link test request.
    TestActivation,
    /// Idle link test confirmation.
    TestConfirmation,
}

impl From<Function> for u8 {
    fn from(value: Function) -> Self {
        match value {
            Function::StartActivation => 0x04,
            Function::StartConfirmation => 0x08,
            Function::StopActivation => 0x10,
            Function::StopConfirmation => 0x20,
            Function::TestActivation => 0x40,
            Function::TestConfirmation => 0x80,
        }
    }
}

/// Framing identity never mixes application transfer with supervisory acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Numbered application transfer with one ASDU.
    Information { send: Sequence, receive: Sequence },
    /// Numbered receive acknowledgement without an ASDU.
    Supervisory { receive: Sequence },
    /// One unnumbered control function without an ASDU.
    Unnumbered(Function),
}

/// Validated complete header; its exact wire length and control format cannot be overwritten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    octets: [u8; HEADER_BYTES],
    kind: Kind,
}

impl TryFrom<[u8; HEADER_BYTES]> for Header {
    type Error = Error;

    fn try_from(octets: [u8; HEADER_BYTES]) -> Result<Self, Self::Error> {
        if octets[0] != 0x68 {
            return Err(Error::Start(octets[0]));
        }
        let length = usize::from(octets[1]);
        if !(4..=MAX_DATA_BYTES).contains(&length) {
            return Err(Error::Length(length));
        }
        let control = &octets[2..];
        let kind = if control[0] & 1 == 0 {
            if control[2] & 1 != 0 {
                return Err(Error::Control);
            }
            if length < MIN_INFORMATION_BYTES - 2 {
                return Err(Error::Payload);
            }
            Kind::Information {
                send: Sequence(u16::from_le_bytes([control[0], control[1]]) >> 1),
                receive: Sequence(u16::from_le_bytes([control[2], control[3]]) >> 1),
            }
        } else if control[0] & 3 == 1 {
            if control[0] != 1 || control[1] != 0 || control[2] & 1 != 0 {
                return Err(Error::Control);
            }
            if length != 4 {
                return Err(Error::Payload);
            }
            Kind::Supervisory {
                receive: Sequence(u16::from_le_bytes([control[2], control[3]]) >> 1),
            }
        } else {
            if control[1..] != [0, 0, 0] {
                return Err(Error::Control);
            }
            let function = match control[0] {
                0x07 => Function::StartActivation,
                0x0b => Function::StartConfirmation,
                0x13 => Function::StopActivation,
                0x23 => Function::StopConfirmation,
                0x43 => Function::TestActivation,
                0x83 => Function::TestConfirmation,
                _ => return Err(Error::Control),
            };
            if length != 4 {
                return Err(Error::Payload);
            }
            Kind::Unnumbered(function)
        };
        Ok(Self { octets, kind })
    }
}

impl TryFrom<(Kind, usize)> for Header {
    type Error = Error;

    /// Derive wire layout from semantic kind and exact body size without narrowing overflow.
    fn try_from((kind, payload_bytes): (Kind, usize)) -> Result<Self, Self::Error> {
        let length = payload_bytes
            .checked_add(4)
            .ok_or(Error::Length(payload_bytes))?;
        if length > MAX_DATA_BYTES {
            return Err(Error::Length(length));
        }
        let mut octets = [0x68, length as u8, 0, 0, 0, 0];
        match kind {
            Kind::Information { send, receive } => {
                octets[2..4].copy_from_slice(&(u16::from(send) << 1).to_le_bytes());
                octets[4..6].copy_from_slice(&(u16::from(receive) << 1).to_le_bytes());
            }
            Kind::Supervisory { receive } => {
                octets[2] = 1;
                octets[4..6].copy_from_slice(&(u16::from(receive) << 1).to_le_bytes());
            }
            Kind::Unnumbered(function) => octets[2] = u8::from(function) | 3,
        }
        Self::try_from(octets)
    }
}

impl Header {
    /// Exact immutable control identity.
    pub fn kind(self) -> Kind {
        self.kind
    }
    /// Exact complete wire size, bounded by the protocol before reading payload bytes.
    pub fn wire_len(self) -> usize {
        usize::from(self.octets[1]) + 2
    }
    /// Borrow the original validated on-wire header.
    pub fn octets(&self) -> &[u8; HEADER_BYTES] {
        &self.octets
    }
    /// Validate an outgoing payload before a byte is appended to the network writer.
    pub fn validate_payload(self, bytes: usize) -> Result<(), Error> {
        if bytes != self.wire_len() - HEADER_BYTES {
            return Err(Error::Payload);
        }
        Ok(())
    }
}

/// Borrowed complete frame view; parsing leaves the caller's stream untouched on failure/incompletion.
pub struct Frame<'a> {
    header: Header,
    payload: &'a [u8],
}

impl<'a> Frame<'a> {
    /// Sealed framing interpretation from the actual received octets.
    pub fn header(&self) -> Header {
        self.header
    }
    /// Borrow exactly one frame's ASDU bytes, excluding following concatenated frames.
    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// Validate the advertised bound as soon as available; never wait for an oversized frame.
    pub fn parse(input: &'a [u8]) -> Result<Option<Self>, Error> {
        if input.first().is_some_and(|octet| *octet != 0x68) {
            return Err(Error::Start(input[0]));
        }
        if input.len() >= 2 && !(4..=MAX_DATA_BYTES).contains(&usize::from(input[1])) {
            return Err(Error::Length(usize::from(input[1])));
        }
        if input.len() < HEADER_BYTES {
            return Ok(None);
        }
        let header =
            Header::try_from([input[0], input[1], input[2], input[3], input[4], input[5]])?;
        let Some(payload) = input.get(HEADER_BYTES..header.wire_len()) else {
            return Ok(None);
        };
        Ok(Some(Self { header, payload }))
    }
}
/// Owned native envelope; construction and encoding retain original APCI/ASDU agreement.
#[derive(Debug)]
pub struct Apdu {
    /// Original validated APCI header.
    pub header: Header,
    /// An I-frame carries exactly one ASDU; S/U frames carry none.
    pub asdu: Option<Asdu>,
}

impl Display for Apdu {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        for octet in self.header.octets() {
            write!(f, "[{octet:02X}]")?;
        }
        if let Some(asdu) = &self.asdu {
            asdu.fmt(f)?;
        }
        Ok(())
    }
}

impl Apdu {
    /// Exact ASDU wire size, including the single validated APCI envelope.
    pub fn information_wire_size(asdu: &Asdu) -> usize {
        HEADER_BYTES + IDENTIFIER_BYTES + asdu.raw.len()
    }
    /// Construct an I-frame only from validated sequence coordinates and exact ASDU bytes.
    pub fn information(asdu: Asdu, send: u16, receive: u16) -> Result<Self, Error> {
        asdu.identifier.validate_payload(&asdu.raw)?;
        let header = Header::try_from((
            Kind::Information {
                send: Sequence::try_from(send)?,
                receive: Sequence::try_from(receive)?,
            },
            IDENTIFIER_BYTES + asdu.raw.len(),
        ))?;
        Ok(Self {
            header,
            asdu: Some(asdu),
        })
    }
    /// Supervisory acknowledgement has no application body.
    pub fn supervisory(receive: u16) -> Result<Self, Error> {
        Ok(Self {
            header: Header::try_from((
                Kind::Supervisory {
                    receive: Sequence::try_from(receive)?,
                },
                0,
            ))?,
            asdu: None,
        })
    }
    /// Exactly one typed link function creates one unnumbered control frame.
    pub fn unnumbered(function: Function) -> Result<Self, Error> {
        Ok(Self {
            header: Header::try_from((Kind::Unnumbered(function), 0))?,
            asdu: None,
        })
    }
}

impl Apdu {
    /// Validate the entire envelope before mutating any caller-owned output bytes.
    pub fn encode(self, output: &mut BytesMut) -> Result<(), Error> {
        let payload_bytes = self
            .asdu
            .as_ref()
            .map_or(0, |asdu| IDENTIFIER_BYTES + asdu.raw.len());
        self.header.validate_payload(payload_bytes)?;
        if let Some(asdu) = &self.asdu {
            asdu.identifier.validate_payload(&asdu.raw)?;
        }
        output.reserve(self.header.wire_len());
        output.extend_from_slice(self.header.octets());
        if let Some(asdu) = self.asdu {
            output.extend_from_slice(&<[u8; IDENTIFIER_BYTES]>::from(asdu.identifier));
            output.extend_from_slice(&asdu.raw);
        }
        Ok(())
    }
}
