//! RFC1006 packet boundaries and class0 transport objects. No S7 parse guessing.

use crate::error::Error;
use bytes::{BufMut, Bytes, BytesMut};

/// RFC1006 permits one class0 TPDU in a packet of at most 65535 octets.
pub const MAX_PACKET_BYTES: usize = 65_535;
/// Packet header consumes four octets of that bound.
pub const MAX_TPDU_BYTES: usize = MAX_PACKET_BYTES - 4;

/// Input-stream framing is distinct from a complete native object's validity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// Only the stream adapter may await additional bytes.
    More {
        /// Required bytes from this packet's first octet.
        needed: usize,
    },
    /// One complete packet is present; following packet bytes remain independent.
    Complete {
        /// Bytes belonging to this packet only.
        bytes: usize,
    },
}

impl Boundary {
    /// Inspect a bounded prefix before retaining the announced payload.
    pub fn inspect(input: &[u8], maximum_tpdu: usize) -> Result<Self, Error> {
        if let Some(version) = input.first() {
            if *version != 3 {
                return Err(Error::Field {
                    field: "TPKT version",
                    value: u64::from(*version),
                });
            }
        }
        if input.len() < 4 {
            return Ok(Self::More { needed: 4 });
        }
        let length = usize::from(u16::from_be_bytes([input[2], input[3]]));
        if length < 7 {
            return Err(Error::Field {
                field: "TPKT length",
                value: length as u64,
            });
        }
        if length - 4 > maximum_tpdu.min(MAX_TPDU_BYTES) {
            return Err(Error::Capacity {
                resource: "TPDU",
                limit: maximum_tpdu.min(MAX_TPDU_BYTES),
            });
        }
        Ok(if input.len() < length {
            Self::More { needed: length }
        } else {
            Self::Complete { bytes: length }
        })
    }
}

/// Validated optional endpoint and size parameters retain their original presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Parameters<'a> {
    /// Optional source endpoint; absence is not a fabricated zero TSAP.
    source: Option<&'a [u8]>,
    /// Optional destination endpoint.
    destination: Option<&'a [u8]>,
    /// Negotiated standard size exponent, if the peer actually provided it.
    size_exponent: Option<u8>,
}

impl<'a> Parameters<'a> {
    /// Original optional source endpoint.
    pub fn source(self) -> Option<&'a [u8]> {
        self.source
    }

    /// Original optional destination endpoint.
    pub fn destination(self) -> Option<&'a [u8]> {
        self.destination
    }

    /// The actual standard TPDU-size exponent, if present.
    pub fn size_exponent(self) -> Option<u8> {
        self.size_exponent
    }

    fn parse(mut input: &'a [u8]) -> Result<Self, Error> {
        let mut result = Self::default();
        while !input.is_empty() {
            let header = input.get(..2).ok_or(Error::Truncated {
                field: "COTP parameter header",
                needed: 2,
                available: input.len(),
            })?;
            let [code, length] = [header[0], header[1]];
            let end = 2 + usize::from(length);
            let body = input.get(2..end).ok_or(Error::Truncated {
                field: "COTP parameter",
                needed: end,
                available: input.len(),
            })?;
            let duplicate = match code {
                0xc0 => {
                    if body.len() != 1 || !(7..=16).contains(&body[0]) {
                        return Err(Error::Field {
                            field: "TPDU size parameter",
                            value: body.first().map_or(0, |value| u64::from(*value)),
                        });
                    }
                    result.size_exponent.replace(body[0]).is_some()
                }
                0xc1 | 0xc2 => {
                    if !(1..=16).contains(&body.len()) {
                        return Err(Error::Field {
                            field: "TSAP length",
                            value: body.len() as u64,
                        });
                    }
                    if code == 0xc1 {
                        result.source.replace(body).is_some()
                    } else {
                        result.destination.replace(body).is_some()
                    }
                }
                other => {
                    return Err(Error::Unsupported {
                        field: "COTP parameter",
                        value: u64::from(other),
                    });
                }
            };
            if duplicate {
                return Err(Error::Field {
                    field: "duplicate COTP parameter",
                    value: u64::from(code),
                });
            }
            input = &input[end..];
        }
        Ok(result)
    }

    /// RFC1006 section6 replaces the ISO default128 with65531 when size is absent.
    pub fn maximum_tpdu(self) -> usize {
        self.size_exponent
            .map_or(MAX_TPDU_BYTES, |size| (1usize << size).min(MAX_TPDU_BYTES))
    }
}

/// Original CR or CC facts, before connection qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connection<'a> {
    /// Reference of the request this confirmation belongs to.
    pub destination_reference: u16,
    /// Original peer reference.
    pub source_reference: u16,
    /// Native class and option bits; the handshake owner qualifies them.
    pub class_options: u8,
    /// Actual optional fields, without peer capability defaults.
    pub parameters: Parameters<'a>,
    /// Connection user data is retained rather than silently dropped.
    pub user_data: &'a [u8],
}

/// One class0 transport object; Data is not guessed to be a valid S7 PDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tpdu<'a> {
    /// Connection request.
    Request(Connection<'a>),
    /// Connection confirmation.
    Confirm(Connection<'a>),
    /// A TSDU fragment, including the original EOT marker.
    Data {
        /// Only this bit ends the transport service data unit.
        end: bool,
        /// All other DT bits are ignored on input by RFC1006 section6.
        payload: &'a [u8],
    },
}

/// Complete validated packet view borrowing only its own declared bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet<'a> {
    /// Reserved octet retained as a raw fact; output always writes zero.
    pub reserved: u8,
    /// Exactly one TPDU.
    pub tpdu: Tpdu<'a>,
}

impl<'a> Packet<'a> {
    /// Decode one exact complete packet. A suffix is never silently discarded.
    pub fn decode(input: &'a [u8], maximum_tpdu: usize) -> Result<Self, Error> {
        let length = match Boundary::inspect(input, maximum_tpdu)? {
            Boundary::More { needed } => {
                return Err(Error::Truncated {
                    field: "TPKT",
                    needed,
                    available: input.len(),
                });
            }
            Boundary::Complete { bytes } => bytes,
        };
        if input.len() != length {
            return Err(Error::Field {
                field: "TPKT trailing bytes",
                value: (input.len() - length) as u64,
            });
        }
        let tpdu = &input[4..];
        let header_end = 1 + usize::from(tpdu[0]);
        let header = tpdu.get(..header_end).ok_or(Error::Truncated {
            field: "COTP header",
            needed: header_end,
            available: tpdu.len(),
        })?;
        let code = *header.get(1).ok_or(Error::Truncated {
            field: "COTP code",
            needed: 2,
            available: header.len(),
        })?;
        let object = match code & 0xf0 {
            0xf0 => {
                if header.len() != 3 {
                    return Err(Error::Field {
                        field: "class0 DT header length",
                        value: header.len() as u64,
                    });
                }
                Tpdu::Data {
                    end: header[2] & 0x80 != 0,
                    payload: &tpdu[header_end..],
                }
            }
            0xe0 | 0xd0 => {
                let fixed = header.get(..7).ok_or(Error::Truncated {
                    field: "COTP connection header",
                    needed: 7,
                    available: header.len(),
                })?;
                let connection = Connection {
                    destination_reference: u16::from_be_bytes([fixed[2], fixed[3]]),
                    source_reference: u16::from_be_bytes([fixed[4], fixed[5]]),
                    class_options: fixed[6],
                    parameters: Parameters::parse(&header[7..])?,
                    user_data: &tpdu[header_end..],
                };
                if code & 0xf0 == 0xe0 {
                    Tpdu::Request(connection)
                } else {
                    Tpdu::Confirm(connection)
                }
            }
            other => {
                return Err(Error::Unsupported {
                    field: "COTP code",
                    value: u64::from(other),
                });
            }
        };
        Ok(Self {
            reserved: input[1],
            tpdu: object,
        })
    }
}

/// Wrap one complete S7 TSDU into bounded class-0 DT packets. TPKT's four
/// octets are outside the TPDU limit; every fragment has its own three-octet
/// DT header, and only the final fragment carries EOT.
pub fn data_packets(payload: &[u8], maximum_tpdu: usize) -> Result<Bytes, Error> {
    crate::pdu::Pdu::try_from(payload)?;
    if !(128..=MAX_TPDU_BYTES).contains(&maximum_tpdu) || payload.len() > usize::from(u16::MAX) {
        return Err(Error::Value("outgoing TSDU or TPDU size"));
    }
    let fragment_bytes = maximum_tpdu - 3;
    let fragments = payload.len().div_ceil(fragment_bytes);
    let mut output = BytesMut::with_capacity(payload.len() + fragments * 7);
    for (index, fragment) in payload.chunks(fragment_bytes).enumerate() {
        output.extend_from_slice(&[3, 0]);
        output.put_u16((fragment.len() + 7) as u16);
        output.extend_from_slice(&[2, 0xf0, if index + 1 == fragments { 0x80 } else { 0 }]);
        output.extend_from_slice(fragment);
    }
    Ok(output.freeze())
}
