//! Exact S7 application boundaries and original header facts.

use crate::error::Error;

/// The actual ROSCTR service shape, independent from a peer's item result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Job request, ten-octet header.
    Job = 1,
    /// Acknowledgement with a mandatory two-octet original error word.
    Ack = 2,
    /// Acknowledgement carrying parameters/data and the error word.
    AckData = 3,
    /// User-data request or response, ten-octet header.
    UserData = 7,
}

impl TryFrom<u8> for Kind {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Job),
            2 => Ok(Self::Ack),
            3 => Ok(Self::AckData),
            7 => Ok(Self::UserData),
            other => Err(Error::Unsupported {
                field: "ROSCTR",
                value: u64::from(other),
            }),
        }
    }
}

/// A complete native application PDU view; no trailing data or fabricated status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pdu<'a> {
    kind: Kind,
    redundancy: u16,
    reference: u16,
    status: Option<u16>,
    parameters: &'a [u8],
    data: &'a [u8],
}

impl<'a> TryFrom<&'a [u8]> for Pdu<'a> {
    type Error = Error;

    fn try_from(input: &'a [u8]) -> Result<Self, Self::Error> {
        let header = input.get(..10).ok_or(Error::Truncated {
            field: "S7 header",
            needed: 10,
            available: input.len(),
        })?;
        if header[0] != 0x32 {
            return Err(Error::Field {
                field: "protocol identifier",
                value: u64::from(header[0]),
            });
        }
        let kind = Kind::try_from(header[1])?;
        let header_length = match kind {
            Kind::Ack | Kind::AckData => 12,
            Kind::Job | Kind::UserData => 10,
        };
        let parameter_length = usize::from(u16::from_be_bytes([header[6], header[7]]));
        let data_length = usize::from(u16::from_be_bytes([header[8], header[9]]));
        let parameter_end = header_length + parameter_length;
        let expected = parameter_end + data_length;
        if input.len() < expected {
            return Err(Error::Truncated {
                field: "S7 PDU",
                needed: expected,
                available: input.len(),
            });
        }
        if input.len() != expected {
            return Err(Error::Field {
                field: "S7 trailing bytes",
                value: (input.len() - expected) as u64,
            });
        }
        Ok(Self {
            kind,
            redundancy: u16::from_be_bytes([header[2], header[3]]),
            reference: u16::from_be_bytes([header[4], header[5]]),
            status: if header_length == 12 {
                Some(u16::from_be_bytes([input[10], input[11]]))
            } else {
                None
            },
            parameters: &input[header_length..parameter_end],
            data: &input[parameter_end..],
        })
    }
}

impl<'a> Pdu<'a> {
    /// Original service shape.
    pub fn kind(self) -> Kind {
        self.kind
    }

    /// Original redundancy word, before application-profile qualification.
    pub fn redundancy(self) -> u16 {
        self.redundancy
    }

    /// Actual request correlation reference; no local allocation occurs here.
    pub fn reference(self) -> u16 {
        self.reference
    }

    /// Exact error word, including values unknown to the local display catalog.
    pub fn status(self) -> Option<u16> {
        self.status
    }

    /// Exact parameter bytes. Function/schema validation has its own native owner.
    pub fn parameters(self) -> &'a [u8] {
        self.parameters
    }

    /// Exact application-data bytes.
    pub fn data(self) -> &'a [u8] {
        self.data
    }
}
