//! One bounded original frame; D5 is never interpreted as a continuation flag.

use crate::{
    error::Error,
    identity::{Address, MeterType, Version},
};
use bytes::{Bytes, BytesMut};

/// Statutory one-octet data-length bound plus thirteen original framing octets.
pub const MAX_FRAME_BYTES: usize = 268;

/// Exact original control byte; function interpretation requires its native edition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control(pub u8);
impl Control {
    /// D7 distinguishes an actual slave response.
    pub fn is_response(self) -> bool {
        self.0 & 0x80 != 0
    }
    /// D6 carries abnormal response evidence.
    pub fn is_error(self) -> bool {
        self.0 & 0x40 != 0
    }
    /// 2018 D3 transfer mode is independent of the native service function.
    pub fn encrypted(self, version: Version) -> bool {
        version == Version::V2018 && self.0 & 8 != 0
    }
    /// Original function identity preserves vendor values without a fake follow-up bit.
    pub fn function(self, version: Version) -> u8 {
        if version == Version::V2018 {
            self.0 & 0x37
        } else {
            self.0 & 0x3f
        }
    }
}

/// One native frame with bounded immutable original data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Original meter type.
    pub meter_type: MeterType,
    /// Original address.
    pub address: Address,
    /// Exact original control byte.
    pub control: Control,
    /// Original data octets; CJ/T188 never applies the DL/T645 0x33 bias.
    pub data: Bytes,
}
impl Frame {
    /// Encode one complete original frame in one bounded wire allocation.
    pub fn encode(&self) -> Result<Bytes, Error> {
        if self.data.len() > 255 {
            return Err(Error::Capacity {
                resource: "frame data bytes",
                limit: 255,
            });
        }
        let mut output = BytesMut::with_capacity(13 + self.data.len());
        output.extend_from_slice(&[0x68, u8::from(self.meter_type)]);
        output.extend_from_slice(self.address.bytes());
        output.extend_from_slice(&[self.control.0, self.data.len() as u8]);
        output.extend_from_slice(&self.data);
        let checksum = output.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        output.extend_from_slice(&[checksum, 0x16]);
        Ok(output.freeze())
    }
    /// Admit exactly one original checksum-qualified frame and retain its data without copying.
    pub fn decode(input: Bytes) -> Result<Self, Error> {
        let length = validate(&input)?;
        if input.len() != length {
            return Err(Error::Field {
                field: "exact complete frame length",
                value: input.len() as u64,
            });
        }
        let meter_type = MeterType::try_from(input[1])?;
        let mut raw = [0; 7];
        raw.copy_from_slice(&input[2..9]);
        Ok(Self {
            meter_type,
            address: Address::try_from(raw)?,
            control: Control(input[9]),
            data: input.slice(11..length - 2),
        })
    }
}

/// Exact bounded resynchronization progress on an arbitrary transport slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scan {
    /// Retain only the earliest original partial candidate after proven noise.
    More { discard: usize },
    /// One complete native object follows proven noise.
    Complete { discard: usize, bytes: usize },
}
impl Scan {
    /// Scan each discarded noise octet once, preserving complete original boundaries.
    pub fn inspect(input: &[u8]) -> Self {
        let mut offset = 0;
        while offset < input.len() {
            if input[offset] != 0x68 {
                offset += 1;
                continue;
            }
            let candidate = &input[offset..];
            if candidate.len() < 11 {
                return Self::More { discard: offset };
            }
            if MeterType::try_from(candidate[1]).is_err() {
                offset += 1;
                continue;
            }
            let bytes = 13 + usize::from(candidate[10]);
            if candidate.len() < bytes {
                return Self::More { discard: offset };
            }
            if validate(&candidate[..bytes]).is_ok() {
                return Self::Complete {
                    discard: offset,
                    bytes,
                };
            }
            offset += 1;
        }
        Self::More { discard: offset }
    }
}
fn validate(input: &[u8]) -> Result<usize, Error> {
    if input.len() < 13 {
        return Err(Error::Truncated {
            field: "frame",
            needed: 13,
            available: input.len(),
        });
    }
    if input[0] != 0x68 {
        return Err(Error::Field {
            field: "frame start",
            value: u64::from(input[0]),
        });
    }
    let length = 13 + usize::from(input[10]);
    if input.len() < length {
        return Err(Error::Truncated {
            field: "frame data",
            needed: length,
            available: input.len(),
        });
    }
    if input[length - 1] != 0x16 {
        return Err(Error::Field {
            field: "frame stop",
            value: u64::from(input[length - 1]),
        });
    }
    let checksum = input[..length - 2]
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    if input[length - 2] != checksum {
        return Err(Error::Checksum);
    }
    Ok(length)
}
