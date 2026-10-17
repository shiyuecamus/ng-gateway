//! Exact MC binary boundaries. Legacy responses require original request qualification.

use crate::error::Error;
use bytes::{BufMut, Bytes, BytesMut};

/// Native binary frame families. ASCII is outside this admitted implementation profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A-compatible command-specific frame without a response length field.
    OneE,
    /// QnA-compatible frame with one outstanding transaction per association.
    ThreeE,
    /// QnA-compatible frame carrying an original serial number.
    FourE,
}

/// Actual five-octet modern destination. Legacy requests use only the PC selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    /// Network number.
    pub network: u8,
    /// PC number.
    pub pc: u8,
    /// Destination module I/O number.
    pub module_io: u16,
    /// Destination module station number.
    pub station: u8,
}

impl Route {
    /// Emit the original modern route in native little-endian order.
    fn encode(self, output: &mut BytesMut) {
        output.extend_from_slice(&[self.network, self.pc]);
        output.put_u16_le(self.module_io);
        output.put_u8(self.station);
    }

    /// Decode an exact five-octet route without filling peer-absent fields.
    fn decode(input: &[u8]) -> Result<Self, Error> {
        let input = input.get(..5).ok_or(Error::Truncated {
            field: "route",
            needed: 5,
            available: input.len(),
        })?;
        Ok(Self {
            network: input[0],
            pc: input[1],
            module_io: u16::from_le_bytes([input[2], input[3]]),
            station: input[4],
        })
    }
}

/// Original request facts required to frame and correlate its complete response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expectation {
    /// Exact original family.
    pub format: Format,
    /// Original destination, echoed only by modern responses.
    pub route: Route,
    /// Present exactly for 4E. Legacy/3E must not fabricate a serial number.
    pub serial: Option<u16>,
    /// Present exactly for 1E; response subheader equals this value plus 0x80.
    pub legacy_command: Option<u8>,
    /// Exact successful response payload footprint qualified from original request units.
    pub payload_bytes: usize,
}

impl Expectation {
    /// Reject inconsistent original-family facts before retaining bytes.
    pub fn validate(self, maximum_bytes: usize) -> Result<(), Error> {
        let valid = match self.format {
            Format::OneE => {
                self.serial.is_none() && self.legacy_command.is_some_and(|command| command <= 5)
            }
            Format::ThreeE => self.serial.is_none() && self.legacy_command.is_none(),
            Format::FourE => self.serial.is_some() && self.legacy_command.is_none(),
        };
        if !valid {
            return Err(Error::Field {
                field: "response expectation",
                value: 0,
            });
        }
        let overhead = self.prefix_bytes() + if self.format == Format::OneE { 1 } else { 2 };
        if maximum_bytes < overhead || self.payload_bytes > maximum_bytes - overhead {
            return Err(Error::Capacity {
                resource: "expected response",
                limit: maximum_bytes,
            });
        }
        Ok(())
    }

    /// Bytes before the original end code in a response.
    fn prefix_bytes(self) -> usize {
        match self.format {
            Format::OneE => 1,
            Format::ThreeE => 9,
            Format::FourE => 13,
        }
    }
}

/// Stream framing cannot confuse truncated transport input with an invalid complete object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// More bytes from this exact frame are required.
    More { needed: usize },
    /// Only this many bytes belong to this original frame.
    Complete { bytes: usize },
}

impl Boundary {
    /// Determine one response boundary using the exact original request facts.
    pub fn inspect(
        input: &[u8],
        expected: Expectation,
        maximum_bytes: usize,
    ) -> Result<Self, Error> {
        expected.validate(maximum_bytes)?;
        let prefix = expected.prefix_bytes();
        let needed = if expected.format == Format::OneE {
            2
        } else {
            prefix
        };
        if input.len() < needed {
            return Ok(Self::More { needed });
        }
        let bytes = if expected.format == Format::OneE {
            let command = expected.legacy_command.ok_or(Error::Field {
                field: "1E command",
                value: 0,
            })?;
            if input[0] != command + 0x80 {
                return Err(Error::Field {
                    field: "1E response command",
                    value: u64::from(input[0]),
                });
            }
            match input[1] {
                0 => 2 + expected.payload_bytes,
                0x5b => 3,
                _ => 2,
            }
        } else {
            let subheader = if expected.format == Format::ThreeE {
                0xd0
            } else {
                0xd4
            };
            if input[..2] != [subheader, 0] {
                return Err(Error::Field {
                    field: "response subheader",
                    value: u64::from(u16::from_le_bytes([input[0], input[1]])),
                });
            }
            let route_offset = if expected.format == Format::ThreeE {
                2
            } else {
                6
            };
            if expected.format == Format::FourE {
                if input[4..6] != [0, 0] {
                    return Err(Error::Field {
                        field: "4E reserved",
                        value: u64::from(u16::from_le_bytes([input[4], input[5]])),
                    });
                }
                if Some(u16::from_le_bytes([input[2], input[3]])) != expected.serial {
                    return Err(Error::Field {
                        field: "4E response serial",
                        value: u64::from(u16::from_le_bytes([input[2], input[3]])),
                    });
                }
            }
            if Route::decode(&input[route_offset..route_offset + 5])? != expected.route {
                return Err(Error::Field {
                    field: "response route",
                    value: 0,
                });
            }
            let length = usize::from(u16::from_le_bytes([input[prefix - 2], input[prefix - 1]]));
            if length < 2 {
                return Err(Error::Field {
                    field: "response data length",
                    value: length as u64,
                });
            }
            prefix + length
        };
        if bytes > maximum_bytes {
            return Err(Error::Capacity {
                resource: "response frame",
                limit: maximum_bytes,
            });
        }
        Ok(if input.len() < bytes {
            Self::More { needed: bytes }
        } else {
            Self::Complete { bytes }
        })
    }
}

/// Original completion fields, including a legacy abnormal code only when present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// One-byte 1E or two-byte 3E/4E original end code.
    pub code: u16,
    /// The following 1E byte exists exactly for end code 5BH.
    pub abnormal: Option<u8>,
}

/// Complete qualified response, borrowing only the declared original frame.
#[derive(Debug, Clone, Copy)]
pub struct Response<'a> {
    /// Original native outcome.
    pub status: Status,
    /// Successful data or original modern error information.
    pub payload: &'a [u8],
}

impl<'a> Response<'a> {
    /// A complete frame cannot absorb a following response or invent successful padding.
    pub fn decode(
        input: &'a [u8],
        expected: Expectation,
        maximum_bytes: usize,
    ) -> Result<Self, Error> {
        let bytes = match Boundary::inspect(input, expected, maximum_bytes)? {
            Boundary::More { needed } => {
                return Err(Error::Truncated {
                    field: "response",
                    needed,
                    available: input.len(),
                })
            }
            Boundary::Complete { bytes } => bytes,
        };
        if bytes != input.len() {
            return Err(Error::Field {
                field: "response trailing bytes",
                value: (input.len() - bytes) as u64,
            });
        }
        let (status, payload) = if expected.format == Format::OneE {
            (
                Status {
                    code: u16::from(input[1]),
                    abnormal: if input[1] == 0x5b {
                        Some(input[2])
                    } else {
                        None
                    },
                },
                &input[if input[1] == 0x5b { 3 } else { 2 }..],
            )
        } else {
            let offset = expected.prefix_bytes();
            (
                Status {
                    code: u16::from_le_bytes([input[offset], input[offset + 1]]),
                    abnormal: None,
                },
                &input[offset + 2..],
            )
        };
        if status.code == 0 && payload.len() != expected.payload_bytes {
            return Err(Error::Field {
                field: "successful response footprint",
                value: payload.len() as u64,
            });
        }
        Ok(Self { status, payload })
    }
}

/// Encode only framing from explicit native request facts; command/address payload
/// ownership remains with the native service encoder, never a driver header shim.
pub fn request(
    expected: Expectation,
    monitoring_timer: u16,
    payload: &[u8],
    maximum_bytes: usize,
) -> Result<Bytes, Error> {
    expected.validate(maximum_bytes)?;
    let prefix = match expected.format {
        Format::OneE => 4,
        Format::ThreeE => 11,
        Format::FourE => 15,
    };
    let total = prefix + payload.len();
    if total > maximum_bytes {
        return Err(Error::Capacity {
            resource: "request frame",
            limit: maximum_bytes,
        });
    }
    let mut output = BytesMut::with_capacity(total);
    match expected.format {
        Format::OneE => output.extend_from_slice(&[
            expected.legacy_command.ok_or(Error::Field {
                field: "1E command",
                value: 0,
            })?,
            expected.route.pc,
        ]),
        Format::ThreeE | Format::FourE => {
            output.extend_from_slice(&[
                if expected.format == Format::ThreeE {
                    0x50
                } else {
                    0x54
                },
                0,
            ]);
            if expected.format == Format::FourE {
                output.put_u16_le(expected.serial.ok_or(Error::Field {
                    field: "4E serial",
                    value: 0,
                })?);
                output.put_u16_le(0);
            }
            expected.route.encode(&mut output);
            output.put_u16_le(
                u16::try_from(payload.len() + 2).map_err(|_| Error::Capacity {
                    resource: "request data length",
                    limit: usize::from(u16::MAX),
                })?,
            );
        }
    }
    output.put_u16_le(monitoring_timer);
    output.extend_from_slice(payload);
    Ok(output.freeze())
}
