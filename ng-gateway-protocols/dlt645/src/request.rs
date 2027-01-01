//! Completely qualified requests and their exact original response shapes.

use crate::{
    address::Address,
    control::{Control, Function, Version},
    di::Di,
    error::Error,
    frame::Frame,
};
use bytes::{Bytes, BytesMut};

/// Original password/permission and operator octets in native transmission order.
#[derive(Clone, Copy)]
pub struct Security {
    /// PA/P0/P1/P2 in original transmission order; never formatted for diagnostics.
    pub password: [u8; 4],
    /// C0/C1/C2/C3 in original transmission order.
    pub operator: [u8; 4],
}

impl Security {
    /// MAC/cipher permission profiles require services absent from this plaintext implementation.
    pub fn validate_plaintext(self) -> Result<(), Error> {
        if self.password[0] > 9 {
            return Err(Error::Unsupported {
                service: "MAC/cipher password permission profile",
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Reply {
    Empty,
    Read { di: Di, sequence: Option<u8> },
    SendOnly,
}

/// One validated, completely encoded original request and response qualification.
#[derive(Clone)]
pub struct Request {
    version: Version,
    address: Address,
    function: Function,
    wire: Bytes,
    reply: Reply,
}

impl Request {
    /// Prepare an addressed read, rejecting unsupported DI widths before any send.
    pub fn read(version: Version, address: Address, di: Di) -> Result<Self, Error> {
        let width = di.width(version)?;
        Self::new(
            version,
            address,
            Function::Read,
            Bytes::copy_from_slice(&di.0.to_le_bytes()[..width]),
            Reply::Read { di, sequence: None },
        )
    }
    /// Prepare the next original service with the exact edition-specific sequence field.
    pub(crate) fn next(
        version: Version,
        address: Address,
        di: Di,
        sequence: u8,
    ) -> Result<Self, Error> {
        let width = di.width(version)?;
        let mut data = BytesMut::with_capacity(width + 1);
        data.extend_from_slice(&di.0.to_le_bytes()[..width]);
        let sequence = if version == Version::V2007 {
            if sequence == 0 {
                return Err(Error::Field {
                    field: "continuation sequence",
                    value: 0,
                });
            }
            data.extend_from_slice(&[sequence]);
            Some(sequence)
        } else {
            None
        };
        Self::new(
            version,
            address,
            Function::ReadNext,
            data.freeze(),
            Reply::Read { di, sequence },
        )
    }
    /// Prepare exact original data bytes; scaling and host types have already been resolved.
    pub fn write(
        version: Version,
        address: Address,
        di: Di,
        value: &[u8],
        security: Security,
    ) -> Result<Self, Error> {
        let width = di.width(version)?;
        let header = width + if version == Version::V2007 { 8 } else { 0 };
        if value.is_empty() || value.len() > 50 - header {
            return Err(Error::Capacity {
                resource: "write data bytes",
                limit: 50 - header,
            });
        }
        let mut data = BytesMut::with_capacity(header + value.len());
        data.extend_from_slice(&di.0.to_le_bytes()[..width]);
        if version == Version::V2007 {
            security.validate_plaintext()?;
            data.extend_from_slice(&security.password);
            data.extend_from_slice(&security.operator);
        }
        data.extend_from_slice(value);
        Self::new(
            version,
            address,
            Function::Write,
            data.freeze(),
            Reply::Empty,
        )
    }
    /// Prepare the original four-octet freeze pattern; cyclic 99 components remain native facts.
    pub fn freeze(version: Version, address: Address, pattern: [u8; 4]) -> Result<Self, Error> {
        for byte in pattern {
            if byte & 0xf > 9 || byte >> 4 > 9 {
                return Err(Error::Field {
                    field: "freeze BCD",
                    value: u64::from(byte),
                });
            }
        }
        let decimal = |byte: u8| (byte >> 4) * 10 + (byte & 15);
        let [minute, hour, day, month] = pattern.map(decimal);
        let valid = if pattern == [0x99; 4] {
            true
        } else if minute > 59 {
            false
        } else if month == 99 && day == 99 && hour == 99 {
            true
        } else if hour > 23 {
            false
        } else if month == 99 && day == 99 {
            true
        } else if month == 99 {
            (1..=31).contains(&day)
        } else {
            let maximum_day = match month {
                1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                4 | 6 | 9 | 11 => 30,
                2 => 29,
                _ => 0,
            };
            day > 0 && day <= maximum_day
        };
        if !valid {
            return Err(Error::Field {
                field: "freeze calendar/cyclic pattern",
                value: u64::from(u32::from_le_bytes(pattern)),
            });
        }
        Self::new(
            version,
            address,
            Function::Freeze,
            Bytes::copy_from_slice(&pattern),
            Reply::Empty,
        )
    }
    /// 1997 maximum demand clear is send-only; 2007 has a correlated 99H response.
    pub fn clear_maximum(
        version: Version,
        address: Address,
        security: Security,
    ) -> Result<Self, Error> {
        let (data, reply) = if version == Version::V1997 {
            (Bytes::new(), Reply::SendOnly)
        } else {
            (Self::security_data(security)?, Reply::Empty)
        };
        Self::new(version, address, Function::ClearMaximum, data, reply)
    }
    /// Clear the meter only in the edition where its original service is defined.
    pub fn clear_meter(
        version: Version,
        address: Address,
        security: Security,
    ) -> Result<Self, Error> {
        Self::new(
            version,
            address,
            Function::ClearMeter,
            Self::security_data(security)?,
            Reply::Empty,
        )
    }
    /// Event clear carries original credentials before the complete four-octet event DI.
    pub fn clear_events(
        version: Version,
        address: Address,
        di: Di,
        security: Security,
    ) -> Result<Self, Error> {
        if di.0 & 0xff != 0xff {
            return Err(Error::Field {
                field: "clear-events DI0",
                value: u64::from(di.0 & 0xff),
            });
        }
        security.validate_plaintext()?;
        let mut data = BytesMut::with_capacity(12);
        data.extend_from_slice(&security.password);
        data.extend_from_slice(&security.operator);
        data.extend_from_slice(&di.0.to_le_bytes());
        Self::new(
            version,
            address,
            Function::ClearEvents,
            data.freeze(),
            Reply::Empty,
        )
    }
    /// A broadcast time request has only complete transport-send evidence.
    pub fn broadcast_time(version: Version, timestamp: [u8; 6]) -> Result<Self, Error> {
        for byte in timestamp {
            if byte & 0xf > 9 || byte >> 4 > 9 {
                return Err(Error::Field {
                    field: "time BCD",
                    value: u64::from(byte),
                });
            }
        }
        Self::new(
            version,
            Address::BROADCAST,
            Function::BroadcastTime,
            Bytes::copy_from_slice(&timestamp),
            Reply::SendOnly,
        )
    }
    /// Borrow the completely encoded native request for byte admission and actual send.
    pub fn wire(&self) -> &Bytes {
        &self.wire
    }
    /// Presence of an application reply is a service fact, never a caller override.
    pub fn expects_response(&self) -> bool {
        !matches!(self.reply, Reply::SendOnly)
    }
    /// Validate address, direction, edition, flags, exception shape, DI and original sequence.
    pub fn response<'a>(&self, frame: &'a Frame) -> Result<&'a [u8], Error> {
        if !self.expects_response() {
            return Err(Error::Unsupported {
                service: "response to send-only request",
            });
        }
        if frame.address != self.address {
            return Err(Error::Field {
                field: "response address",
                value: 0,
            });
        }
        if !frame.control.is_response() || frame.control.function(self.version)? != self.function {
            return Err(Error::Field {
                field: "response direction/function",
                value: u64::from(frame.control.0),
            });
        }
        if frame.control.is_exception() {
            if frame.control.has_more() || frame.data.len() != 1 {
                return Err(Error::Field {
                    field: "exception shape",
                    value: frame.data.len() as u64,
                });
            }
            return Err(Error::Exception { raw: frame.data[0] });
        }
        match self.reply {
            Reply::Empty => {
                if frame.control.has_more() || !frame.data.is_empty() {
                    return Err(Error::Field {
                        field: "empty acknowledgement",
                        value: frame.data.len() as u64,
                    });
                }
                Ok(&[])
            }
            Reply::Read { di, sequence } => {
                let width = di.width(self.version)?;
                if Di::decode(&frame.data, self.version)? != di {
                    return Err(Error::Field {
                        field: "response DI",
                        value: u64::from(Di::decode(&frame.data, self.version)?.0),
                    });
                }
                let mut end = frame.data.len();
                if let Some(sequence) = sequence {
                    if end <= width {
                        return Err(Error::Truncated {
                            field: "response sequence",
                            needed: width + 1,
                            available: end,
                        });
                    }
                    if frame.data[end - 1] != sequence {
                        return Err(Error::Field {
                            field: "response sequence",
                            value: u64::from(frame.data[end - 1]),
                        });
                    }
                    end -= 1;
                }
                Ok(&frame.data[width..end])
            }
            Reply::SendOnly => Err(Error::Unsupported {
                service: "send-only response",
            }),
        }
    }
    fn new(
        version: Version,
        address: Address,
        function: Function,
        data: Bytes,
        reply: Reply,
    ) -> Result<Self, Error> {
        if !address.is_unicast() && !matches!(reply, Reply::SendOnly) {
            return Err(Error::Unsupported {
                service: "nonunicast addressed request",
            });
        }
        let code = function.code(version)?;
        if !matches!(function, Function::Read | Function::ReadNext) && data.len() > 50 {
            return Err(Error::Capacity {
                resource: "write data field",
                limit: 50,
            });
        }
        let wire = Frame {
            address,
            control: Control(code),
            data,
        }
        .encode()?;
        Ok(Self {
            version,
            address,
            function,
            wire,
            reply,
        })
    }
    fn security_data(security: Security) -> Result<Bytes, Error> {
        security.validate_plaintext()?;
        let mut data = BytesMut::with_capacity(8);
        data.extend_from_slice(&security.password);
        data.extend_from_slice(&security.operator);
        Ok(data.freeze())
    }
}
